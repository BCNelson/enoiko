//! Plugin discovery + dispatch + admin management. Implements
//! [`PluginDispatchPort`] and [`PluginManagementPort`] over a
//! [`PluginExecutor`] per plugin — in production a sandboxed worker process
//! ([`super::worker`]), in unit tests the in-process runtime.
//!
//! Discovery scans a directory of plugin subdirectories (each `plugin.toml` +
//! `.wasm`) at startup; a plugin that fails validation or load is audit-logged
//! and skipped, never fatal. Dispatch builds a fresh sandbox per invocation on
//! the blocking pool, so a slow or hostile plugin never stalls async workers or
//! the upload path that triggered it.
//!
//! The same in-memory plugin set backs both ports, guarded by an `RwLock`: a
//! management op (install / toggle / remove) takes the write lock and is
//! reflected on the live dispatch path with no restart. Enable/disable state is
//! persisted as a `.disabled` marker file in the plugin's own directory so it
//! survives a restart without a database.
//!
//! **Permissions.** A plugin is *active* (receives events) when it is enabled
//! AND every permission it marks `required` is granted. Grants live in a
//! [`DecisionStore`] (Postgres in production); the copy here is loaded at
//! startup by [`ExtismPluginManager::load_grants`] and updated on every
//! decision. Until it is loaded, nothing is granted, so a plugin with a
//! required permission starts inactive: the manager fails closed.
//!
//! **Upgrades.** Installing an id that is already installed, at another
//! version, upgrades it. One that declares no new permission replaces the
//! running version at once. One that does is held under `.held/{id}/`
//! (mode `hold`), or activated with its new permissions denied
//! (`apply_denied`). A run already in progress keeps the executor it
//! started with. Copying a new version over a plugin's directory by hand
//! skips all of this: it loads at the next start with its new permissions
//! undecided, so denied.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::Semaphore;

use super::decisions::{DecisionStore, Decisions, MemoryDecisionStore};
use super::delivery_queue::{NewDelivery, PgDeliveryQueue};
use super::executor::{ExecutorFactory, PluginExecutor};
use super::host_calls::{PluginCallService, RunScope};
use super::limits::{self, LimitValues, PluginLimits};
use super::log_store::PluginLogStore;
use super::manifest::{self, PermissionDecl, PluginManifest};
use super::queue_monitor::PluginMonitor;
use super::runtime::{HostBridge, InvokeOutcome, InvokeResult, NoHost};
use super::settings::{self, SettingsSchema};
use crate::application::ports::plugin_ports::{
    DeliveryInfo, DeliveryState, EVENT_PLUGIN_CALL_COMPLETED, GrantState, HeldUpgradeInfo, LogPage,
    LogQuery, OXICLOUD_PLUGIN_ABI, PermissionInfo, PluginAlert, PluginContext, PluginDispatchPort,
    PluginEvent, PluginInfo, PluginInput, PluginLogEvent, PluginManagementPort, PluginMgmtError,
    QueueRollup, QueueStatus, RetentionSettings, UpgradeMode, event_export_name,
};
use crate::application::ports::plugin_ports::{LimitInfo, SettingInfo};
use crate::application::ports::principal_ports::PrincipalRegistry;
use crate::common::config::PluginConfig;
use tokio::sync::broadcast;

/// Name of the marker file that, when present in a plugin's directory, loads it
/// disabled. Created/removed by [`PluginManagementPort::set_enabled`].
const DISABLED_MARKER: &str = ".disabled";

/// Directory under the plugins root holding upgrades waiting for approval,
/// one `{id}/` each. Dot-named, so discovery never loads it as a plugin.
const HELD_DIR: &str = ".held";

/// A validated, loadable plugin held in memory.
struct LoadedPlugin {
    id: String,
    name: String,
    version: String,
    abi: u32,
    /// Subscribed events, each with the priority its deliveries get.
    subscribe: HashMap<String, i16>,
    /// Whether dispatch delivers events to this plugin. Mirrors the on-disk
    /// `.disabled` marker.
    enabled: bool,
    /// The plugin's own directory (not necessarily named after `id`). Used to
    /// write the disabled marker and to delete the plugin on removal.
    dir: PathBuf,
    runtime: Arc<dyn PluginExecutor>,
    /// What the running version's manifest declares.
    declared: BTreeMap<String, PermissionDecl>,
    /// The same names, shared with every run's host bridge.
    declared_set: Arc<BTreeSet<String>>,
    /// The admin's decisions (the [`DecisionStore`] copy). No entry: undecided.
    grants: Decisions,
    /// This plugin's upgrade mode, if the admin set one.
    mode_override: Option<UpgradeMode>,
    /// An upgrade waiting for approval.
    held: Option<HeldUpgrade>,
    /// The author's recommended limits.
    recommended: LimitValues,
    /// The admin's limit overrides.
    limit_overrides: LimitValues,
    /// The manifest's settings schema.
    settings_schema: SettingsSchema,
    /// The admin's stored settings values (checked against the schema when
    /// read, so a value an upgrade no longer accepts is not used).
    settings_values: serde_json::Map<String, serde_json::Value>,
}

/// A stored, not running, version (see the module doc).
#[derive(Clone)]
struct HeldUpgrade {
    version: String,
    declared: BTreeMap<String, PermissionDecl>,
    dir: PathBuf,
}

impl LoadedPlugin {
    fn new(
        manifest: PluginManifest,
        dir: PathBuf,
        runtime: Arc<dyn PluginExecutor>,
        enabled: bool,
    ) -> Self {
        let declared_set = Arc::new(manifest.permissions.keys().cloned().collect());
        Self {
            id: manifest.plugin.id,
            name: manifest.plugin.name,
            version: manifest.plugin.version,
            abi: manifest.plugin.abi,
            subscribe: manifest.events.priorities(),
            enabled,
            dir,
            runtime,
            declared: manifest.permissions,
            declared_set,
            grants: Decisions::new(),
            mode_override: None,
            held: None,
            recommended: manifest.limits,
            limit_overrides: LimitValues::new(),
            settings_schema: manifest.settings,
            settings_values: serde_json::Map::new(),
        }
    }

    fn limits(&self, cfg: &PluginConfig) -> (PluginLimits, Vec<LimitInfo>) {
        limits::resolve(cfg, &self.recommended, &self.limit_overrides)
    }

    fn settings(&self) -> (serde_json::Map<String, serde_json::Value>, Vec<SettingInfo>) {
        settings::resolve(&self.settings_schema, &self.settings_values)
    }

    /// Swap in a new version's manifest and executor, keeping the admin's
    /// state (enabled, grants, mode). The held upgrade, if any, is dropped:
    /// it was judged against the version being replaced.
    fn replace_version(&mut self, manifest: PluginManifest, runtime: Arc<dyn PluginExecutor>) {
        self.name = manifest.plugin.name;
        self.version = manifest.plugin.version;
        self.abi = manifest.plugin.abi;
        self.subscribe = manifest.events.priorities();
        self.declared_set = Arc::new(manifest.permissions.keys().cloned().collect());
        self.declared = manifest.permissions;
        self.recommended = manifest.limits;
        self.settings_schema = manifest.settings;
        self.runtime = runtime;
        self.held = None;
    }

    fn grant_state(&self, permission: &str) -> GrantState {
        match self.grants.get(permission) {
            Some(true) => GrantState::Granted,
            Some(false) => GrantState::Denied,
            None => GrantState::Undecided,
        }
    }

    fn missing_required(&self) -> Vec<String> {
        self.declared
            .iter()
            .filter(|(name, d)| d.required && !self.grant_state(name).is_granted())
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// Events reach it: the admin enabled it and nothing required is missing.
    fn active(&self) -> bool {
        self.enabled && self.missing_required().is_empty()
    }

    fn permission_infos<'a>(
        &self,
        declared: impl Iterator<Item = (&'a String, &'a PermissionDecl)>,
    ) -> Vec<PermissionInfo> {
        declared
            .map(|(name, d)| PermissionInfo {
                name: name.clone(),
                reason: d.reason.clone(),
                required: d.required,
                grant: self.grant_state(name),
                broad: crate::application::ports::plugin_ports::BROAD_PERMISSIONS
                    .contains(&name.as_str()),
            })
            .collect()
    }

    fn info(&self, default_mode: UpgradeMode, cfg: &PluginConfig) -> PluginInfo {
        let mut subscriptions: Vec<String> = self.subscribe.keys().cloned().collect();
        subscriptions.sort();
        let held_upgrade = self.held.as_ref().map(|h| HeldUpgradeInfo {
            version: h.version.clone(),
            new_permissions: self.permission_infos(
                h.declared
                    .iter()
                    .filter(|(name, _)| !self.declared.contains_key(*name)),
            ),
        });
        PluginInfo {
            id: self.id.clone(),
            name: self.name.clone(),
            version: self.version.clone(),
            abi: self.abi,
            subscriptions,
            enabled: self.enabled,
            active: self.active(),
            permissions: self.permission_infos(self.declared.iter()),
            missing_required: self.missing_required(),
            held_upgrade,
            upgrade_mode_override: self.mode_override,
            upgrade_mode: self.mode_override.unwrap_or(default_mode),
            limits: self.limits(cfg).1,
            settings: self.settings().1,
        }
    }
}

/// Owns all loaded plugins and dispatches events to them.
pub struct ExtismPluginManager {
    config: PluginConfig,
    /// Root directory plugins are discovered in and installed into.
    root_dir: PathBuf,
    plugins: RwLock<Vec<LoadedPlugin>>,
    /// Per-plugin structured log storage (shared with the maintenance task).
    log_store: Arc<PluginLogStore>,
    /// Caps concurrent invocations on the queue-less path
    /// ([`Self::dispatch_direct`], unit tests). With a queue, the delivery
    /// runner holds the equivalent cap and nothing is shed.
    invocation_sem: Arc<Semaphore>,
    /// Builds each plugin's executor (see [`super::executor`]).
    executor_factory: ExecutorFactory,
    /// The durable queue dispatch writes to. `None` only in unit tests,
    /// where dispatch runs the plugin directly (see [`Self::dispatch_direct`]).
    deliveries: Option<Arc<PgDeliveryQueue>>,
    /// Answers v1 host calls. `None`: every host call is refused as
    /// `unavailable` (v0 plugins never make one).
    calls: Option<Arc<PluginCallService>>,
    /// Queue gauges, rollups and alerts, for the admin reads.
    monitor: Option<Arc<PluginMonitor>>,
    /// Where permission decisions are kept. In memory until DI wires
    /// Postgres ([`Self::set_decision_store`]).
    decision_store: Arc<dyn DecisionStore>,
    /// Where plugins are registered as authors (`auth.principals`), so what
    /// they create or move names them. `None` until DI wires it, and in unit
    /// tests, where nothing is written.
    principals: Option<Arc<dyn PrincipalRegistry>>,
}

impl ExtismPluginManager {
    /// Scan `dir` for plugins and build a manager from those that validate and
    /// load. Returns an empty manager (logging the cause) if `dir` is absent or
    /// unreadable — a missing plugins directory is normal, not an error.
    ///
    /// `executor_factory` decides where plugins run: production passes
    /// [`super::worker::supervisor::WorkerExecutor::factory`], unit tests
    /// [`super::executor::InProcessExecutor::factory`].
    pub fn load_from_dir(
        config: PluginConfig,
        dir: &Path,
        executor_factory: ExecutorFactory,
    ) -> Self {
        // The log root is a sibling of the plugins dir by default (or the
        // configured override); it lives outside any individual plugin dir so a
        // plugin uninstall (`remove_dir_all`) never wipes another's logs.
        let log_dir = config
            .log_dir
            .clone()
            .unwrap_or_else(|| dir.join(".plugin-logs"));
        let log_store = Arc::new(PluginLogStore::new(
            log_dir.clone(),
            config.log_max_file_bytes,
            config.log_max_segments,
            RetentionSettings {
                retention_days: config.log_retention_days,
                max_bytes: config.log_total_max_bytes,
            },
            config.log_queue_capacity,
        ));
        let invocation_sem = Arc::new(Semaphore::new(config.max_concurrent_invocations.max(1)));

        let mut plugins = Vec::new();
        let mut rejected = 0usize;

        let entries = match std::fs::read_dir(dir) {
            Ok(e) => e,
            Err(e) => {
                tracing::info!(
                    target: "oxicloud::plugins",
                    dir = %dir.display(),
                    error = %e,
                    "plugins directory not readable; no plugins loaded"
                );
                return Self {
                    config,
                    root_dir: dir.to_path_buf(),
                    plugins: RwLock::new(plugins),
                    log_store,
                    invocation_sem,
                    executor_factory,
                    deliveries: None,
                    calls: None,
                    monitor: None,
                    decision_store: Arc::new(MemoryDecisionStore::default()),
                    principals: None,
                };
            }
        };

        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            // Never treat the log root, held upgrades or an install's temp
            // dir as a plugin directory.
            if path == log_dir
                || path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with('.'))
            {
                continue;
            }
            match Self::load_one(&config, &path, &executor_factory) {
                Ok(loaded) => {
                    tracing::info!(
                        target: "oxicloud::plugins",
                        plugin_id = %loaded.id,
                        enabled = loaded.enabled,
                        dir = %path.display(),
                        "plugin loaded"
                    );
                    plugins.push(loaded);
                }
                Err(reason) => {
                    rejected += 1;
                    tracing::warn!(
                        target: "audit",
                        event = "plugin.load_rejected",
                        reason = reason,
                        plugin_dir = %path.display(),
                        "👮🏻‍♂️ plugin rejected at load"
                    );
                }
            }
        }

        for plugin in &mut plugins {
            plugin.held = Self::read_held(dir, &plugin.id);
        }

        tracing::info!(
            target: "oxicloud::plugins",
            loaded = plugins.len(),
            rejected,
            dir = %dir.display(),
            "plugin discovery complete"
        );
        Self {
            config,
            root_dir: dir.to_path_buf(),
            plugins: RwLock::new(plugins),
            log_store,
            invocation_sem,
            executor_factory,
            deliveries: None,
            calls: None,
            monitor: None,
            decision_store: Arc::new(MemoryDecisionStore::default()),
            principals: None,
        }
    }

    /// A held upgrade for `id` left by an earlier process, if its manifest
    /// still validates and names the same id.
    fn read_held(root: &Path, id: &str) -> Option<HeldUpgrade> {
        let dir = root.join(HELD_DIR).join(id);
        let toml_str = std::fs::read_to_string(dir.join("plugin.toml")).ok()?;
        match manifest::parse_and_validate(&toml_str) {
            Ok(m) if m.plugin.id == id => Some(HeldUpgrade {
                version: m.plugin.version,
                declared: m.permissions,
                dir,
            }),
            _ => {
                tracing::warn!(
                    target: "oxicloud::plugins",
                    plugin_id = id,
                    dir = %dir.display(),
                    "ignoring an unreadable held upgrade"
                );
                None
            }
        }
    }

    /// Keep permission decisions in `store` from now on. DI calls this, then
    /// [`Self::load_grants`], before any delivery runs.
    pub fn set_decision_store(&mut self, store: Arc<dyn DecisionStore>) {
        self.decision_store = store;
    }

    /// Register plugins as authors in `registry` from now on. DI calls this
    /// before [`Self::load_grants`], which registers every loaded plugin.
    pub fn set_principal_registry(&mut self, registry: Arc<dyn PrincipalRegistry>) {
        self.principals = Some(registry);
    }

    /// Record `id` (under its current name) as an author. A failure is
    /// logged, not returned: the plugin still runs, and its action service
    /// registers it again before its first write (`PluginActionService`).
    async fn register_principal(&self, id: &str) {
        let Some(registry) = &self.principals else {
            return;
        };
        let name = self
            .read_plugins()
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.name.clone());
        let Some(name) = name else {
            return;
        };
        if let Err(e) = registry.register_plugin(id, &name).await {
            tracing::warn!(
                target: "oxicloud::plugins",
                plugin_id = %id,
                error = %e,
                "registering a plugin as an author failed; its first write retries"
            );
        }
    }

    /// Load every plugin's decisions and upgrade mode from the store.
    pub async fn load_grants(&self) -> Result<(), String> {
        let mut all = self.decision_store.load_all().await?;
        for plugin in self.write_plugins().iter_mut() {
            let stored = all.remove(&plugin.id).unwrap_or_default();
            plugin.grants = stored.decisions;
            plugin.mode_override = stored.mode;
            plugin.limit_overrides = stored.limits;
            plugin.settings_values = stored.settings;
            if !plugin.missing_required().is_empty() {
                tracing::info!(
                    target: "oxicloud::plugins",
                    plugin_id = %plugin.id,
                    missing = ?plugin.missing_required(),
                    "plugin inactive until its required permissions are granted"
                );
            }
        }
        let ids: Vec<String> = self.read_plugins().iter().map(|p| p.id.clone()).collect();
        for id in ids {
            self.publish_limits(&id);
            self.register_principal(&id).await;
        }
        Ok(())
    }

    /// Tell the scheduler the plugin's current fuel and concurrency limits
    /// (or, when it is gone, to forget it).
    fn publish_limits(&self, id: &str) {
        let Some(monitor) = &self.monitor else {
            return;
        };
        let fuel = self
            .read_plugins()
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.limits(&self.config).0.fuel());
        let now = std::time::Instant::now();
        let mut st = monitor.lock();
        match fuel {
            Some(f) => st.set_limits(id, f, now),
            None => st.forget(id),
        }
    }

    fn default_mode(&self) -> UpgradeMode {
        if self.config.hold_upgrades {
            UpgradeMode::Hold
        } else {
            UpgradeMode::ApplyDenied
        }
    }

    fn info_of(&self, id: &str) -> Result<PluginInfo, PluginMgmtError> {
        let default = self.default_mode();
        self.read_plugins()
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.info(default, &self.config))
            .ok_or(PluginMgmtError::NotFound)
    }

    /// Route dispatch through the durable queue. Production always does
    /// (DI); without it, dispatch runs plugins directly with no retries,
    /// which only unit tests rely on.
    pub fn set_delivery_queue(&mut self, queue: Arc<PgDeliveryQueue>) {
        self.deliveries = Some(queue);
    }

    /// Wire the queue monitor. Set once, at startup, by DI.
    pub fn set_monitor(&mut self, monitor: Arc<PluginMonitor>) {
        self.monitor = Some(monitor);
    }

    /// Wire the host-call service. Set once, at startup, by DI.
    pub fn set_call_service(&mut self, calls: Arc<PluginCallService>) {
        self.calls = Some(calls);
    }

    /// Ids of the enabled plugins, sorted, for the delivery runner's rotation.
    pub fn enabled_plugin_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .read_plugins()
            .iter()
            .filter(|p| p.active())
            .map(|p| p.id.clone())
            .collect();
        ids.sort();
        ids
    }

    /// Run one event handler of an installed, enabled plugin, blocking until
    /// it ends. `None` when the plugin is gone or disabled, so the caller can
    /// give the delivery back. The delivery runner's only door into plugins.
    /// `delivery_id` is recorded on every call the run makes.
    pub fn execute(
        &self,
        plugin_id: &str,
        event: &str,
        user_id: Option<String>,
        invocation_id: &str,
        payload: serde_json::Value,
        delivery_id: Option<uuid::Uuid>,
    ) -> Option<InvokeResult> {
        let (runtime, cfg, scope) = {
            let plugins = self.read_plugins();
            let plugin = plugins.iter().find(|p| p.id == plugin_id && p.active())?;
            let (cfg, scope) = self.run_setup(plugin);
            (plugin.runtime.clone(), cfg, scope)
        };
        let host = self.host_for(plugin_id, delivery_id, scope, &cfg);
        let input_json = match build_input(plugin_id, event, user_id, invocation_id, payload) {
            Ok(j) => j,
            Err(e) => {
                return Some(InvokeResult {
                    outcome: InvokeOutcome::MalformedInput {
                        size: 0,
                        max: cfg.max_input_bytes,
                    },
                    logs: vec![("error".to_string(), format!("input serialization: {e}"))],
                    fuel_used: 0,
                });
            }
        };
        Some(runtime.invoke(
            &cfg,
            &event_export_name(event),
            invocation_id,
            &input_json,
            host,
        ))
    }

    /// One run's config (the instance config with the plugin's limits in
    /// place) and what its host calls may do.
    fn run_setup(&self, plugin: &LoadedPlugin) -> (PluginConfig, RunScope) {
        let (limits, _) = plugin.limits(&self.config);
        let scope = RunScope {
            subscribes_call_completed: plugin.subscribe.contains_key(EVENT_PLUGIN_CALL_COMPLETED),
            declared: plugin.declared_set.clone(),
            settings: Arc::new(plugin.settings().0),
            max_inflight: limits.max_inflight,
            action_timeout: Duration::from_millis(limits.action_timeout_ms),
        };
        (limits.apply_to(&self.config), scope)
    }

    /// The host-call bridge for one run of `plugin_id`, starting now.
    fn host_for(
        &self,
        plugin_id: &str,
        delivery_id: Option<uuid::Uuid>,
        scope: RunScope,
        cfg: &PluginConfig,
    ) -> Arc<dyn HostBridge> {
        match &self.calls {
            Some(calls) => {
                let deadline = std::time::Instant::now()
                    + std::time::Duration::from_millis(cfg.invocation_timeout_ms);
                calls.bridge_for(plugin_id, delivery_id, scope, deadline)
            }
            None => Arc::new(NoHost),
        }
    }

    /// The shared log store, handed to the maintenance task by DI.
    pub fn log_store(&self) -> Arc<PluginLogStore> {
        self.log_store.clone()
    }

    /// Validate and load a single plugin directory. Returns a stable audit
    /// `reason` key on rejection.
    fn load_one(
        config: &PluginConfig,
        dir: &Path,
        executor_factory: &ExecutorFactory,
    ) -> Result<LoadedPlugin, &'static str> {
        let manifest_path = dir.join("plugin.toml");
        if !manifest_path.exists() {
            return Err("no_manifest");
        }
        let toml_str =
            std::fs::read_to_string(&manifest_path).map_err(|_| "manifest_unreadable")?;
        let manifest = manifest::parse_and_validate(&toml_str).map_err(|e| e.reason())?;

        // The entrypoint becomes a path joined onto the plugin dir; reject a
        // traversal-unsafe value on disk too (mirrors the `install` check), so a
        // hand-placed manifest can't read a `.wasm` outside its own directory.
        if !is_safe_component(&manifest.plugin.entrypoint) {
            return Err("bad_entrypoint");
        }

        let wasm_path = dir.join(&manifest.plugin.entrypoint);
        let wasm_bytes = std::fs::read(&wasm_path).map_err(|_| "wasm_unreadable")?;

        let runtime = executor_factory(&manifest.plugin.id, wasm_bytes, config);
        // Probe a throwaway instance: abi must match AND every subscribed event
        // must have its `on_<event>` handler exported.
        let required_exports: Vec<String> = manifest
            .events
            .subscribe
            .iter()
            .map(|s| event_export_name(s.event()))
            .collect();
        Self::probe(config, runtime.as_ref(), &required_exports)?;

        let enabled = !dir.join(DISABLED_MARKER).exists();
        Ok(LoadedPlugin::new(
            manifest,
            dir.to_path_buf(),
            runtime,
            enabled,
        ))
    }

    /// Probe loadability, mapping the runtime outcome to a stable reason key.
    fn probe(
        config: &PluginConfig,
        runtime: &dyn PluginExecutor,
        required_exports: &[String],
    ) -> Result<(), &'static str> {
        match runtime.check_loadable(config, required_exports) {
            InvokeOutcome::Ok => Ok(()),
            InvokeOutcome::AbiMismatch { .. } => Err("abi_mismatch"),
            InvokeOutcome::MissingExport(_) => Err("missing_export"),
            InvokeOutcome::SandboxUnavailable(_) => Err("sandbox_unavailable"),
            InvokeOutcome::WorkerFailed(_) => Err("worker_failed"),
            _ => Err("not_loadable"),
        }
    }

    /// Number of successfully loaded plugins (used by DI for the startup summary
    /// and by tests).
    pub fn loaded_count(&self) -> usize {
        self.read_plugins().len()
    }

    /// Drop the cached compiled module of every plugin idle past the configured
    /// TTL, reclaiming memory. Driven by a periodic timer in DI; the next event
    /// to a freed plugin recompiles transparently.
    pub fn evict_idle_compiled(&self) {
        let ttl = Duration::from_secs(self.config.cache_idle_ttl_secs);
        let mut evicted = 0usize;
        for plugin in self.read_plugins().iter() {
            if plugin.runtime.evict_if_idle(ttl) {
                evicted += 1;
            }
        }
        if evicted > 0 {
            tracing::debug!(
                target: "oxicloud::plugins",
                evicted,
                "evicted idle compiled plugin modules"
            );
        }
    }

    fn read_plugins(&self) -> std::sync::RwLockReadGuard<'_, Vec<LoadedPlugin>> {
        self.plugins.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write_plugins(&self) -> std::sync::RwLockWriteGuard<'_, Vec<LoadedPlugin>> {
        self.plugins.write().unwrap_or_else(|e| e.into_inner())
    }

    fn monitor(&self) -> Result<&Arc<PluginMonitor>, PluginMgmtError> {
        self.monitor
            .as_ref()
            .ok_or_else(|| PluginMgmtError::Io("no queue monitor configured".to_string()))
    }

    fn queue(&self) -> Result<&Arc<PgDeliveryQueue>, PluginMgmtError> {
        self.deliveries
            .as_ref()
            .ok_or_else(|| PluginMgmtError::Io("no delivery queue configured".to_string()))
    }

    /// `NotFound` unless a plugin with this id is currently installed. Checked
    /// before any log-file access so an HTTP-supplied id can't reach the
    /// filesystem for a plugin that doesn't exist.
    fn ensure_installed(&self, id: &str) -> Result<(), PluginMgmtError> {
        if self.read_plugins().iter().any(|p| p.id == id) {
            Ok(())
        } else {
            Err(PluginMgmtError::NotFound)
        }
    }
}

/// The JSON a handler receives (`PluginInput`).
fn build_input(
    plugin_id: &str,
    event: &str,
    user_id: Option<String>,
    invocation_id: &str,
    payload: serde_json::Value,
) -> Result<String, serde_json::Error> {
    serde_json::to_string(&PluginInput {
        abi: OXICLOUD_PLUGIN_ABI,
        event: event.to_string(),
        context: PluginContext {
            plugin_id: plugin_id.to_string(),
            user_id,
            invocation_id: invocation_id.to_string(),
        },
        payload,
    })
}

impl ExtismPluginManager {
    /// Dispatch without a queue: run each target now, once, on the blocking
    /// pool, shedding past `max_concurrent_invocations`. **Unit tests only**:
    /// production always has a queue (see [`Self::set_delivery_queue`]).
    fn dispatch_direct(&self, event: &PluginEvent, targets: Vec<(String, i16)>) {
        for (plugin_id, _) in targets {
            let Ok(permit) = self.invocation_sem.clone().try_acquire_owned() else {
                tracing::warn!(
                    target: "audit",
                    event = "plugin.dispatch_shed",
                    reason = "at_capacity",
                    plugin_id = %plugin_id,
                    invocation_id = %event.invocation_id,
                    plugin_event = %event.name,
                    "👮🏻‍♂️ plugin event dropped: invocation limit reached"
                );
                continue;
            };
            let runtime = match self.read_plugins().iter().find(|p| p.id == plugin_id) {
                Some(p) => p.runtime.clone(),
                None => continue,
            };
            let Ok(input_json) = build_input(
                &plugin_id,
                event.name,
                event.user_id.clone(),
                &event.invocation_id,
                event.payload.clone(),
            ) else {
                continue;
            };
            let invocation_id = event.invocation_id.clone();
            let export = event_export_name(event.name);
            let log_store = self.log_store.clone();
            let Some((run_cfg, scope)) = self
                .read_plugins()
                .iter()
                .find(|p| p.id == plugin_id)
                .map(|p| self.run_setup(p))
            else {
                continue;
            };
            let host = self.host_for(&plugin_id, None, scope, &run_cfg);
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let result = runtime.invoke(&run_cfg, &export, &invocation_id, &input_json, host);
                log_store.append(&plugin_id, &invocation_id, &result.logs, &result.outcome);
            });
        }
    }
}

impl PluginDispatchPort for ExtismPluginManager {
    fn dispatch(&self, event: PluginEvent) {
        let targets: Vec<(String, i16)> = self
            .read_plugins()
            .iter()
            .filter_map(|p| {
                p.active()
                    .then(|| p.subscribe.get(event.name))
                    .flatten()
                    .map(|prio| (p.id.clone(), *prio))
            })
            .collect();
        if targets.is_empty() {
            return;
        }

        match &self.deliveries {
            Some(queue) => {
                let rows: Vec<NewDelivery> = targets
                    .into_iter()
                    .map(|(plugin_id, priority)| NewDelivery {
                        plugin_id,
                        event: event.name.to_string(),
                        user_id: event.user_id.clone(),
                        invocation_id: event.invocation_id.clone(),
                        payload: event.payload.clone(),
                        priority,
                    })
                    .collect();
                let queue = queue.clone();
                // The producers of today's v0 events call this after their
                // own commit, off the request path, so the enqueue is
                // spawned. A producer inside a transaction uses
                // `delivery_queue::enqueue_in_tx` instead (the outbox).
                tokio::spawn(async move {
                    if let Err(e) = queue.enqueue(&rows).await {
                        tracing::warn!(
                            target: "audit",
                            event = "plugin.enqueue_failed",
                            reason = "db_error",
                            plugin_event = %rows[0].event,
                            invocation_id = %rows[0].invocation_id,
                            deliveries = rows.len(),
                            error = %e,
                            "👮🏻‍♂️ plugin event lost: its deliveries could not be queued"
                        );
                    }
                });
            }
            None => self.dispatch_direct(&event, targets),
        }
    }

    fn has_subscribers(&self, event: &str) -> bool {
        self.read_plugins()
            .iter()
            .any(|p| p.active() && p.subscribe.contains_key(event))
    }
}

/// Installs and upgrades.
impl ExtismPluginManager {
    /// An executor for `wasm`, after checking it loads: the ABI matches and
    /// every subscribed event's handler is exported.
    fn probed_runtime(
        &self,
        manifest: &PluginManifest,
        wasm: Vec<u8>,
    ) -> Result<Arc<dyn PluginExecutor>, PluginMgmtError> {
        let required_exports: Vec<String> = manifest
            .events
            .subscribe
            .iter()
            .map(|s| event_export_name(s.event()))
            .collect();
        let runtime = (self.executor_factory)(&manifest.plugin.id, wasm, &self.config);
        // With the limits it will run with (its recommendations, capped),
        // so a plugin that needs more memory than the default is not
        // refused for want of it.
        let cfg = limits::resolve(&self.config, &manifest.limits, &LimitValues::new())
            .0
            .apply_to(&self.config);
        Self::probe(&cfg, runtime.as_ref(), &required_exports)
            .map_err(PluginMgmtError::Rejected)?;
        Ok(runtime)
    }

    /// Write a version into a fresh temp dir under the root and return it,
    /// so a crash mid-write never leaves a half-written plugin discoverable
    /// (the dir is dot-named, so discovery skips it).
    fn stage(
        &self,
        manifest_toml: &str,
        entrypoint: &str,
        wasm: &[u8],
    ) -> Result<PathBuf, PluginMgmtError> {
        let io = |e: std::io::Error| PluginMgmtError::Io(e.to_string());
        std::fs::create_dir_all(&self.root_dir).map_err(io)?;
        let tmp = tempfile::Builder::new()
            .prefix(".tmp-install-")
            .tempdir_in(&self.root_dir)
            .map_err(io)?;
        std::fs::write(tmp.path().join("plugin.toml"), manifest_toml).map_err(io)?;
        std::fs::write(tmp.path().join(entrypoint), wasm).map_err(io)?;
        Ok(tmp.keep())
    }

    async fn install_new(
        &self,
        manifest: PluginManifest,
        manifest_toml: &str,
        wasm: &[u8],
        runtime: Arc<dyn PluginExecutor>,
    ) -> Result<PluginInfo, PluginMgmtError> {
        let id = manifest.plugin.id.clone();
        let target = self.root_dir.join(&id);
        if target.exists() {
            return Err(PluginMgmtError::IdExists);
        }
        // Decisions left by an earlier plugin of this id (a directory deleted
        // by hand skips `remove`) must not carry over to this one.
        self.decision_store
            .forget(&id)
            .await
            .map_err(PluginMgmtError::Io)?;
        let staged = self.stage(manifest_toml, &manifest.plugin.entrypoint, wasm)?;

        // Hold the write lock across the collision check and the rename so two
        // concurrent installs of the same id cannot race. A block, not
        // `drop`: the guard is not `Send`, and the await below must not see
        // it in scope.
        let info = {
            let mut plugins = self.write_plugins();
            if plugins.iter().any(|p| p.id == id) || target.exists() {
                let _ = std::fs::remove_dir_all(&staged);
                return Err(PluginMgmtError::IdExists);
            }
            if let Err(e) = std::fs::rename(&staged, &target) {
                let _ = std::fs::remove_dir_all(&staged);
                return Err(PluginMgmtError::Io(e.to_string()));
            }
            let loaded = LoadedPlugin::new(manifest, target, runtime, true);
            let info = loaded.info(self.default_mode(), &self.config);
            plugins.push(loaded);
            info
        };
        self.publish_limits(&id);
        self.register_principal(&id).await;
        Ok(info)
    }

    /// Put the staged version in place of the running one. The directory
    /// swap goes through a set-aside copy, so a failure leaves the running
    /// version where it was.
    fn activate(
        &self,
        id: &str,
        manifest: PluginManifest,
        staged: PathBuf,
        runtime: Arc<dyn PluginExecutor>,
    ) -> Result<(), PluginMgmtError> {
        let mut plugins = self.write_plugins();
        let Some(plugin) = plugins.iter_mut().find(|p| p.id == id) else {
            let _ = std::fs::remove_dir_all(&staged);
            return Err(PluginMgmtError::NotFound);
        };
        let live = plugin.dir.clone();
        let aside = self
            .root_dir
            .join(format!(".old-{id}-{}", uuid::Uuid::new_v4()));
        if let Err(e) = std::fs::rename(&live, &aside) {
            let _ = std::fs::remove_dir_all(&staged);
            return Err(PluginMgmtError::Io(e.to_string()));
        }
        if let Err(e) = std::fs::rename(&staged, &live) {
            let _ = std::fs::rename(&aside, &live);
            let _ = std::fs::remove_dir_all(&staged);
            return Err(PluginMgmtError::Io(e.to_string()));
        }
        // The admin's switch belongs to the plugin, not the version.
        if aside.join(DISABLED_MARKER).exists() {
            let _ = std::fs::write(live.join(DISABLED_MARKER), b"");
        }
        if let Err(e) = std::fs::remove_dir_all(&aside) {
            tracing::warn!(
                target: "oxicloud::plugins",
                plugin_id = id,
                dir = %aside.display(),
                error = %e,
                "could not delete the replaced version's directory"
            );
        }
        // A held upgrade was judged against the version just replaced.
        if let Some(held) = plugin.held.take()
            && held.dir.exists()
        {
            let _ = std::fs::remove_dir_all(&held.dir);
        }
        plugin.replace_version(manifest, runtime);
        drop(plugins);
        // Its recommendations may have changed.
        self.publish_limits(id);
        Ok(())
    }

    /// Store the staged version as `id`'s held upgrade, replacing any
    /// earlier one.
    fn hold(
        &self,
        id: &str,
        manifest: PluginManifest,
        staged: PathBuf,
    ) -> Result<(), PluginMgmtError> {
        let io = |e: std::io::Error| PluginMgmtError::Io(e.to_string());
        let held_root = self.root_dir.join(HELD_DIR);
        std::fs::create_dir_all(&held_root).map_err(io)?;
        let dir = held_root.join(id);
        let mut plugins = self.write_plugins();
        let Some(plugin) = plugins.iter_mut().find(|p| p.id == id) else {
            let _ = std::fs::remove_dir_all(&staged);
            return Err(PluginMgmtError::NotFound);
        };
        if dir.exists() {
            std::fs::remove_dir_all(&dir).map_err(io)?;
        }
        if let Err(e) = std::fs::rename(&staged, &dir) {
            let _ = std::fs::remove_dir_all(&staged);
            return Err(io(e));
        }
        plugin.held = Some(HeldUpgrade {
            version: manifest.plugin.version,
            declared: manifest.permissions,
            dir,
        });
        Ok(())
    }

    /// Mirror decisions the store has just recorded.
    fn cache_decisions(&self, id: &str, decisions: &[(String, bool)]) {
        if let Some(plugin) = self.write_plugins().iter_mut().find(|p| p.id == id) {
            for (name, granted) in decisions {
                plugin.grants.insert(name.clone(), *granted);
            }
        }
    }
}

#[async_trait]
impl PluginManagementPort for ExtismPluginManager {
    fn list(&self) -> Vec<PluginInfo> {
        let default = self.default_mode();
        let mut infos: Vec<PluginInfo> = self
            .read_plugins()
            .iter()
            .map(|p| p.info(default, &self.config))
            .collect();
        infos.sort_by(|a, b| a.id.cmp(&b.id));
        infos
    }

    fn set_enabled(&self, id: &str, enabled: bool) -> Result<(), PluginMgmtError> {
        let mut plugins = self.write_plugins();
        let plugin = plugins
            .iter_mut()
            .find(|p| p.id == id)
            .ok_or(PluginMgmtError::NotFound)?;

        let marker = plugin.dir.join(DISABLED_MARKER);
        if enabled {
            match std::fs::remove_file(&marker) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(PluginMgmtError::Io(e.to_string())),
            }
        } else {
            std::fs::write(&marker, b"").map_err(|e| PluginMgmtError::Io(e.to_string()))?;
        }
        plugin.enabled = enabled;
        Ok(())
    }

    async fn install(
        &self,
        manifest_toml: &str,
        wasm: Vec<u8>,
    ) -> Result<PluginInfo, PluginMgmtError> {
        // Validate the manifest and the wasm before touching the filesystem.
        let manifest = manifest::parse_and_validate(manifest_toml)
            .map_err(|e| PluginMgmtError::Rejected(e.reason()))?;

        // `id` becomes a directory name and `entrypoint` a filename — both must
        // be single, traversal-free path components.
        if !is_safe_component(&manifest.plugin.id) {
            return Err(PluginMgmtError::Rejected("bad_id"));
        }
        if !is_safe_component(&manifest.plugin.entrypoint) {
            return Err(PluginMgmtError::Rejected("bad_entrypoint"));
        }
        let runtime = self.probed_runtime(&manifest, wasm.clone())?;

        let id = manifest.plugin.id.clone();
        let current = self.read_plugins().iter().find(|p| p.id == id).map(|p| {
            (
                p.version.clone(),
                p.declared.keys().cloned().collect::<BTreeSet<_>>(),
                p.mode_override,
            )
        });
        let Some((version, declared, mode)) = current else {
            return self
                .install_new(manifest, manifest_toml, &wasm, runtime)
                .await;
        };
        if version == manifest.plugin.version {
            return Err(PluginMgmtError::IdExists);
        }

        // An upgrade. Only a permission the running version does not declare
        // needs a decision; the others keep theirs.
        let new: Vec<String> = manifest
            .permissions
            .keys()
            .filter(|k| !declared.contains(*k))
            .cloned()
            .collect();
        let staged = self.stage(manifest_toml, &manifest.plugin.entrypoint, &wasm)?;
        let mode = mode.unwrap_or(self.default_mode());
        if new.is_empty() || mode == UpgradeMode::ApplyDenied {
            if !new.is_empty() {
                // Recorded, so the admin view says "denied", not "undecided".
                let denied: Vec<(String, bool)> = new.iter().map(|p| (p.clone(), false)).collect();
                if let Err(e) = self.decision_store.decide(&id, &denied, None).await {
                    let _ = std::fs::remove_dir_all(&staged);
                    return Err(PluginMgmtError::Io(e));
                }
                self.cache_decisions(&id, &denied);
            }
            let to = manifest.plugin.version.clone();
            self.activate(&id, manifest, staged, runtime)?;
            tracing::info!(
                target: "audit",
                event = "plugin.upgraded",
                reason = if new.is_empty() { "no_new_permissions" } else { "apply_denied" },
                plugin_id = %id,
                from = %version,
                to = %to,
                denied = ?new,
                "👮🏻‍♂️ plugin upgraded"
            );
        } else {
            let held_version = manifest.plugin.version.clone();
            self.hold(&id, manifest, staged)?;
            tracing::info!(
                target: "audit",
                event = "plugin.upgrade_held",
                reason = "new_permissions",
                plugin_id = %id,
                running = %version,
                held = %held_version,
                new_permissions = ?new,
                "👮🏻‍♂️ plugin upgrade held for approval"
            );
        }
        // A new version may carry a new name.
        self.register_principal(&id).await;
        self.info_of(&id)
    }

    async fn install_bundle(&self, zip: Vec<u8>) -> Result<PluginInfo, PluginMgmtError> {
        use std::io::{Cursor, Read};

        // Aggregate decompressed ceiling, enforced as each entry is unpacked so
        // a zip bomb can't blow up memory before validation (the route also caps
        // the compressed body). We only ever extract two named entries.
        let max_decompressed: u64 = self.config.max_bundle_decompressed_bytes;

        let mut archive = zip::ZipArchive::new(Cursor::new(zip))
            .map_err(|_| PluginMgmtError::Rejected("bad_zip"))?;

        // Locate `plugin.toml` — at the archive root or under a single wrapping
        // folder (e.g. `myplugin/plugin.toml`).
        // zip 9's `file_names()` returns `Result<Cow<'_, str>,
        // ZipError>` items (was `&str` in zip 8). Skip undecodeable
        // entries — matches the pre-upgrade "we never saw it" behaviour
        // and preserves the `bad_zip` → `Rejected` surface for genuinely
        // malformed bundles that fail at `ZipArchive::new` upstream.
        let manifest_name = archive
            .file_names()
            .filter_map(|r| r.ok())
            .find(|n| !n.ends_with('/') && (n == "plugin.toml" || n.ends_with("/plugin.toml")))
            .map(|n| n.into_owned())
            .ok_or(PluginMgmtError::Rejected("no_manifest_in_zip"))?;

        let mut manifest_toml = String::new();
        {
            let entry = archive
                .by_name(&manifest_name)
                .map_err(|_| PluginMgmtError::Rejected("no_manifest_in_zip"))?;
            entry
                .take(max_decompressed + 1)
                .read_to_string(&mut manifest_toml)
                .map_err(|_| PluginMgmtError::Rejected("bad_zip"))?;
        }
        if manifest_toml.len() as u64 > max_decompressed {
            return Err(PluginMgmtError::Rejected("too_large"));
        }

        // Parse just to learn the entrypoint name; `install` does the full
        // validation (and rejects a traversal-unsafe entrypoint).
        let manifest = manifest::parse_and_validate(&manifest_toml)
            .map_err(|e| PluginMgmtError::Rejected(e.reason()))?;

        // Resolve the entrypoint relative to the manifest's folder in the zip.
        let prefix = match manifest_name.rfind('/') {
            Some(i) => &manifest_name[..=i],
            None => "",
        };
        let wasm_name = format!("{prefix}{}", manifest.plugin.entrypoint);

        // Budget the wasm against what the manifest already consumed.
        let remaining = max_decompressed - manifest_toml.len() as u64;
        let mut wasm = Vec::new();
        {
            let entry = archive
                .by_name(&wasm_name)
                .map_err(|_| PluginMgmtError::Rejected("entrypoint_not_in_zip"))?;
            entry
                .take(remaining + 1)
                .read_to_end(&mut wasm)
                .map_err(|_| PluginMgmtError::Rejected("bad_zip"))?;
        }
        if wasm.len() as u64 > remaining {
            return Err(PluginMgmtError::Rejected("too_large"));
        }

        self.install(&manifest_toml, wasm).await
    }

    async fn remove(&self, id: &str) -> Result<(), PluginMgmtError> {
        let removed = {
            let mut plugins = self.write_plugins();
            let pos = plugins
                .iter()
                .position(|p| p.id == id)
                .ok_or(PluginMgmtError::NotFound)?;
            plugins.remove(pos)
        };
        // Its row stays, so what it created or moved still names it.
        if let Some(registry) = &self.principals
            && let Err(e) = registry.retire_plugin(id).await
        {
            tracing::warn!(
                target: "oxicloud::plugins",
                plugin_id = %id,
                error = %e,
                "marking a removed plugin's author record failed; it still reads as installed"
            );
        }
        // A later install of the same id starts undecided, whoever wrote it.
        if let Err(e) = self.decision_store.forget(id).await {
            tracing::warn!(
                target: "oxicloud::plugins",
                plugin_id = %id,
                error = %e,
                "forgetting a removed plugin's grants failed; a reinstall clears them"
            );
        }
        if let Some(held) = &removed.held {
            let _ = std::fs::remove_dir_all(&held.dir);
        }
        self.publish_limits(id);
        // Its pending deliveries can never run now. Cancelled (kept for the
        // record until retention prunes them), not deleted.
        if let Some(queue) = &self.deliveries {
            let queue = queue.clone();
            let plugin_id = id.to_string();
            tokio::spawn(async move {
                if let Err(e) = queue.cancel_all(&plugin_id, "plugin_removed").await {
                    tracing::warn!(
                        target: "oxicloud::plugins",
                        plugin_id = %plugin_id,
                        error = %e,
                        "cancelling a removed plugin's deliveries failed"
                    );
                }
            });
        }
        // Also reclaim the plugin's logs so a later reinstall of the same id
        // doesn't inherit stale entries.
        self.log_store.remove_plugin_logs(id);
        match std::fs::remove_dir_all(&removed.dir) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(PluginMgmtError::Io(e.to_string())),
        }
    }

    async fn set_permission(
        &self,
        id: &str,
        permission: &str,
        granted: bool,
        caller_id: uuid::Uuid,
    ) -> Result<PluginInfo, PluginMgmtError> {
        let declared = {
            let plugins = self.read_plugins();
            let plugin = plugins
                .iter()
                .find(|p| p.id == id)
                .ok_or(PluginMgmtError::NotFound)?;
            plugin.declared.contains_key(permission)
        };
        if !declared {
            return Err(PluginMgmtError::Rejected("not_declared"));
        }
        let decision = [(permission.to_string(), granted)];
        self.decision_store
            .decide(id, &decision, Some(caller_id))
            .await
            .map_err(PluginMgmtError::Io)?;
        self.cache_decisions(id, &decision);
        tracing::info!(
            target: "audit",
            event = "plugin.permission_changed",
            reason = if granted { "granted" } else { "denied" },
            plugin_id = %id,
            permission,
            caller_id = %caller_id,
            "👮🏻‍♂️ plugin permission {}",
            if granted { "granted" } else { "denied" }
        );
        self.info_of(id)
    }

    async fn approve_upgrade(
        &self,
        id: &str,
        grant: Vec<String>,
        caller_id: uuid::Uuid,
    ) -> Result<PluginInfo, PluginMgmtError> {
        let (held, running) = {
            let plugins = self.read_plugins();
            let plugin = plugins
                .iter()
                .find(|p| p.id == id)
                .ok_or(PluginMgmtError::NotFound)?;
            let held = plugin.held.clone().ok_or(PluginMgmtError::NothingHeld)?;
            (held, plugin.version.clone())
        };
        let new: BTreeSet<String> = {
            let plugins = self.read_plugins();
            let declared = plugins
                .iter()
                .find(|p| p.id == id)
                .map(|p| p.declared.keys().cloned().collect::<BTreeSet<_>>())
                .unwrap_or_default();
            held.declared
                .keys()
                .filter(|k| !declared.contains(*k))
                .cloned()
                .collect()
        };
        if let Some(stray) = grant.iter().find(|g| !new.contains(*g)) {
            tracing::info!(
                target: "audit",
                event = "plugin.upgrade_rejected",
                reason = "not_a_new_permission",
                plugin_id = %id,
                permission = %stray,
                caller_id = %caller_id,
                "👮🏻‍♂️ upgrade approval refused: grants a permission the upgrade does not add"
            );
            return Err(PluginMgmtError::Rejected("not_a_new_permission"));
        }

        // Re-read and re-check what is on disk: it is what will run.
        let io = |e: std::io::Error| PluginMgmtError::Io(e.to_string());
        let manifest_toml = std::fs::read_to_string(held.dir.join("plugin.toml")).map_err(io)?;
        let manifest = manifest::parse_and_validate(&manifest_toml)
            .map_err(|e| PluginMgmtError::Rejected(e.reason()))?;
        if manifest.plugin.id != id || !is_safe_component(&manifest.plugin.entrypoint) {
            return Err(PluginMgmtError::Rejected("bad_held_upgrade"));
        }
        let wasm = std::fs::read(held.dir.join(&manifest.plugin.entrypoint)).map_err(io)?;
        let runtime = self.probed_runtime(&manifest, wasm.clone())?;

        // Decided before the swap: if the swap fails, the running version
        // does not declare these, so the stored decisions change nothing.
        let decisions: Vec<(String, bool)> =
            new.iter().map(|p| (p.clone(), grant.contains(p))).collect();
        self.decision_store
            .decide(id, &decisions, Some(caller_id))
            .await
            .map_err(PluginMgmtError::Io)?;
        self.cache_decisions(id, &decisions);

        // Activate from a staged copy of what was checked; `activate` removes
        // the held dir once the swap is done.
        let staged = self.stage(&manifest_toml, &manifest.plugin.entrypoint, &wasm)?;
        let to = manifest.plugin.version.clone();
        self.activate(id, manifest, staged, runtime)?;
        tracing::info!(
            target: "audit",
            event = "plugin.upgrade_approved",
            reason = "approved",
            plugin_id = %id,
            from = %running,
            to = %to,
            granted = ?grant,
            caller_id = %caller_id,
            "👮🏻‍♂️ plugin upgrade approved"
        );
        self.register_principal(id).await;
        self.info_of(id)
    }

    async fn reject_upgrade(
        &self,
        id: &str,
        caller_id: uuid::Uuid,
    ) -> Result<PluginInfo, PluginMgmtError> {
        let held = {
            let mut plugins = self.write_plugins();
            let plugin = plugins
                .iter_mut()
                .find(|p| p.id == id)
                .ok_or(PluginMgmtError::NotFound)?;
            plugin.held.take().ok_or(PluginMgmtError::NothingHeld)?
        };
        if let Err(e) = std::fs::remove_dir_all(&held.dir)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(PluginMgmtError::Io(e.to_string()));
        }
        tracing::info!(
            target: "audit",
            event = "plugin.upgrade_rejected",
            reason = "rejected_by_admin",
            plugin_id = %id,
            version = %held.version,
            caller_id = %caller_id,
            "👮🏻‍♂️ plugin upgrade rejected"
        );
        self.info_of(id)
    }

    async fn set_limits(
        &self,
        id: &str,
        overrides: BTreeMap<String, Option<u64>>,
        caller_id: uuid::Uuid,
    ) -> Result<PluginInfo, PluginMgmtError> {
        self.ensure_installed(id)?;
        let set: LimitValues = overrides
            .iter()
            .filter_map(|(k, v)| v.map(|v| (k.clone(), v)))
            .collect();
        limits::validate_overrides(&set).map_err(PluginMgmtError::Invalid)?;
        if let Some(k) = overrides
            .keys()
            .find(|k| limits::LimitKey::parse(k).is_none())
        {
            return Err(PluginMgmtError::Invalid(format!("unknown limit '{k}'")));
        }
        let changes: Vec<(String, Option<u64>)> = overrides.into_iter().collect();
        self.decision_store
            .set_limits(id, &changes, Some(caller_id))
            .await
            .map_err(PluginMgmtError::Io)?;
        if let Some(plugin) = self.write_plugins().iter_mut().find(|p| p.id == id) {
            for (k, v) in &changes {
                match v {
                    Some(v) => plugin.limit_overrides.insert(k.clone(), *v),
                    None => plugin.limit_overrides.remove(k),
                };
            }
        }
        self.publish_limits(id);
        tracing::info!(
            target: "audit",
            event = "plugin.limits_changed",
            reason = "admin_override",
            plugin_id = %id,
            changes = ?changes,
            caller_id = %caller_id,
            "👮🏻‍♂️ plugin limits changed"
        );
        self.info_of(id)
    }

    async fn set_settings(
        &self,
        id: &str,
        values: serde_json::Map<String, serde_json::Value>,
        caller_id: uuid::Uuid,
    ) -> Result<PluginInfo, PluginMgmtError> {
        let schema = self
            .read_plugins()
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.settings_schema.clone())
            .ok_or(PluginMgmtError::NotFound)?;
        let mut changes: Vec<(String, Option<serde_json::Value>)> = Vec::new();
        for (key, value) in values {
            let spec = schema
                .get(&key)
                .ok_or_else(|| PluginMgmtError::Invalid(format!("unknown setting '{key}'")))?;
            if value.is_null() {
                changes.push((key, None));
                continue;
            }
            settings::check_value(spec, &value)
                .map_err(|why| PluginMgmtError::Invalid(format!("{key}: {why}")))?;
            if matches!(
                spec.kind,
                settings::SettingKind::User | settings::SettingKind::Group
            ) {
                let uuid = value
                    .as_str()
                    .and_then(|s| uuid::Uuid::parse_str(s).ok())
                    .ok_or_else(|| PluginMgmtError::Invalid(format!("{key}: not an id")))?;
                let exists = self
                    .decision_store
                    .subject_exists(spec.kind, uuid)
                    .await
                    .map_err(PluginMgmtError::Io)?;
                if !exists {
                    return Err(PluginMgmtError::Invalid(format!(
                        "{key}: no such {}",
                        spec.kind.name()
                    )));
                }
            }
            changes.push((key, Some(value)));
        }
        self.decision_store
            .set_settings(id, &changes, Some(caller_id))
            .await
            .map_err(PluginMgmtError::Io)?;
        if let Some(plugin) = self.write_plugins().iter_mut().find(|p| p.id == id) {
            for (k, v) in &changes {
                match v {
                    Some(v) => plugin.settings_values.insert(k.clone(), v.clone()),
                    None => plugin.settings_values.remove(k),
                };
            }
        }
        let keys: Vec<&str> = changes.iter().map(|(k, _)| k.as_str()).collect();
        tracing::info!(
            target: "audit",
            event = "plugin.settings_changed",
            reason = "admin_edit",
            plugin_id = %id,
            keys = ?keys,
            caller_id = %caller_id,
            "👮🏻‍♂️ plugin settings changed"
        );
        self.info_of(id)
    }

    async fn set_upgrade_mode(
        &self,
        id: &str,
        mode: Option<UpgradeMode>,
        caller_id: uuid::Uuid,
    ) -> Result<PluginInfo, PluginMgmtError> {
        self.ensure_installed(id)?;
        self.decision_store
            .set_mode(id, mode, Some(caller_id))
            .await
            .map_err(PluginMgmtError::Io)?;
        if let Some(plugin) = self.write_plugins().iter_mut().find(|p| p.id == id) {
            plugin.mode_override = mode;
        }
        tracing::info!(
            target: "audit",
            event = "plugin.upgrade_mode_changed",
            reason = mode.map_or("instance_default", UpgradeMode::as_str),
            plugin_id = %id,
            caller_id = %caller_id,
            "👮🏻‍♂️ plugin upgrade mode changed"
        );
        self.info_of(id)
    }

    async fn read_logs(&self, id: &str, query: LogQuery) -> Result<LogPage, PluginMgmtError> {
        self.ensure_installed(id)?;
        Ok(self.log_store.read_page(id, query).await)
    }

    async fn clear_logs(&self, id: &str) -> Result<(), PluginMgmtError> {
        self.ensure_installed(id)?;
        self.log_store.clear(id).await;
        Ok(())
    }

    async fn get_retention(&self, id: &str) -> Result<RetentionSettings, PluginMgmtError> {
        self.ensure_installed(id)?;
        Ok(self.log_store.get_retention(id).await)
    }

    async fn set_retention(
        &self,
        id: &str,
        settings: RetentionSettings,
    ) -> Result<(), PluginMgmtError> {
        self.ensure_installed(id)?;
        self.log_store.set_retention(id, settings).await;
        Ok(())
    }

    async fn list_deliveries(
        &self,
        id: &str,
        state: Option<DeliveryState>,
        limit: usize,
    ) -> Result<Vec<DeliveryInfo>, PluginMgmtError> {
        self.ensure_installed(id)?;
        self.queue()?
            .list(id, state, limit)
            .await
            .map_err(|e| PluginMgmtError::Io(e.to_string()))
    }

    async fn retry_delivery(
        &self,
        id: &str,
        delivery_id: uuid::Uuid,
    ) -> Result<(), PluginMgmtError> {
        self.ensure_installed(id)?;
        match self.queue()?.retry(id, delivery_id).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(PluginMgmtError::NotFound),
            Err(e) => Err(PluginMgmtError::Io(e.to_string())),
        }
    }

    async fn cancel_delivery(
        &self,
        id: &str,
        delivery_id: uuid::Uuid,
    ) -> Result<(), PluginMgmtError> {
        self.ensure_installed(id)?;
        match self.queue()?.cancel(id, delivery_id).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(PluginMgmtError::NotFound),
            Err(e) => Err(PluginMgmtError::Io(e.to_string())),
        }
    }

    fn subscribe_logs(&self) -> broadcast::Receiver<PluginLogEvent> {
        self.log_store.subscribe()
    }

    async fn queue_status(&self, id: &str) -> Result<QueueStatus, PluginMgmtError> {
        self.ensure_installed(id)?;
        self.monitor()?
            .status(id)
            .await
            .map_err(|e| PluginMgmtError::Io(e.to_string()))
    }

    async fn queue_rollups(
        &self,
        id: &str,
        minutes: u32,
    ) -> Result<Vec<QueueRollup>, PluginMgmtError> {
        self.ensure_installed(id)?;
        self.monitor()?
            .rollups(id, minutes)
            .await
            .map_err(|e| PluginMgmtError::Io(e.to_string()))
    }

    async fn alerts(
        &self,
        id: Option<&str>,
        include_resolved: bool,
    ) -> Result<Vec<PluginAlert>, PluginMgmtError> {
        if let Some(id) = id {
            self.ensure_installed(id)?;
        }
        self.monitor()?
            .alerts(id, include_resolved)
            .await
            .map_err(|e| PluginMgmtError::Io(e.to_string()))
    }
}

/// Whether `s` is a single, traversal-free path component safe to use as a
/// directory or file name under the plugins root.
fn is_safe_component(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && !s.contains('/')
        && !s.contains('\\')
        && !s.contains('\0')
}
