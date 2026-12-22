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

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::Semaphore;

use super::delivery_queue::{NewDelivery, PgDeliveryQueue};
use super::executor::{ExecutorFactory, PluginExecutor};
use super::host_calls::PluginCallService;
use super::log_store::PluginLogStore;
use super::manifest;
use super::queue_monitor::PluginMonitor;
use super::runtime::{HostBridge, InvokeOutcome, InvokeResult, NoHost};
use crate::application::ports::plugin_ports::{
    DeliveryInfo, DeliveryState, EVENT_PLUGIN_CALL_COMPLETED, LogPage, LogQuery,
    OXICLOUD_PLUGIN_ABI, PluginAlert, PluginContext, PluginDispatchPort, PluginEvent, PluginInfo,
    PluginInput, PluginLogEvent, PluginManagementPort, PluginMgmtError, QueueRollup, QueueStatus,
    RetentionSettings, event_export_name,
};
use crate::common::config::PluginConfig;
use tokio::sync::broadcast;

/// Name of the marker file that, when present in a plugin's directory, loads it
/// disabled. Created/removed by [`PluginManagementPort::set_enabled`].
const DISABLED_MARKER: &str = ".disabled";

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
}

impl LoadedPlugin {
    fn info(&self) -> PluginInfo {
        let mut subscriptions: Vec<String> = self.subscribe.keys().cloned().collect();
        subscriptions.sort();
        PluginInfo {
            id: self.id.clone(),
            name: self.name.clone(),
            version: self.version.clone(),
            abi: self.abi,
            subscriptions,
            enabled: self.enabled,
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
                };
            }
        };

        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            // Never treat the log root as a plugin directory.
            if path == log_dir {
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
        }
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
            .filter(|p| p.enabled)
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
        let (runtime, woken) = {
            let plugins = self.read_plugins();
            let plugin = plugins.iter().find(|p| p.id == plugin_id && p.enabled)?;
            (
                plugin.runtime.clone(),
                plugin.subscribe.contains_key(EVENT_PLUGIN_CALL_COMPLETED),
            )
        };
        let host = self.host_for(plugin_id, delivery_id, woken);
        let input_json = match build_input(plugin_id, event, user_id, invocation_id, payload) {
            Ok(j) => j,
            Err(e) => {
                return Some(InvokeResult {
                    outcome: InvokeOutcome::MalformedInput {
                        size: 0,
                        max: self.config.max_input_bytes,
                    },
                    logs: vec![("error".to_string(), format!("input serialization: {e}"))],
                    fuel_used: 0,
                });
            }
        };
        Some(runtime.invoke(
            &self.config,
            &event_export_name(event),
            invocation_id,
            &input_json,
            host,
        ))
    }

    /// The host-call bridge for one run of `plugin_id`, starting now.
    fn host_for(
        &self,
        plugin_id: &str,
        delivery_id: Option<uuid::Uuid>,
        subscribes_call_completed: bool,
    ) -> Arc<dyn HostBridge> {
        match &self.calls {
            Some(calls) => {
                let deadline = std::time::Instant::now()
                    + std::time::Duration::from_millis(self.config.invocation_timeout_ms);
                calls.bridge_for(plugin_id, delivery_id, subscribes_call_completed, deadline)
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

        Ok(LoadedPlugin {
            id: manifest.plugin.id,
            name: manifest.plugin.name,
            version: manifest.plugin.version,
            abi: manifest.plugin.abi,
            subscribe: manifest.events.priorities(),
            enabled: !dir.join(DISABLED_MARKER).exists(),
            dir: dir.to_path_buf(),
            runtime,
        })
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
            let config = self.config.clone();
            let invocation_id = event.invocation_id.clone();
            let export = event_export_name(event.name);
            let log_store = self.log_store.clone();
            let host = self.host_for(
                &plugin_id,
                None,
                self.read_plugins().iter().any(|p| {
                    p.id == plugin_id && p.subscribe.contains_key(EVENT_PLUGIN_CALL_COMPLETED)
                }),
            );
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let result = runtime.invoke(&config, &export, &invocation_id, &input_json, host);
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
                p.enabled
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
            .any(|p| p.enabled && p.subscribe.contains_key(event))
    }
}

#[async_trait]
impl PluginManagementPort for ExtismPluginManager {
    fn list(&self) -> Vec<PluginInfo> {
        let mut infos: Vec<PluginInfo> = self.read_plugins().iter().map(|p| p.info()).collect();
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

    fn install(&self, manifest_toml: &str, wasm: Vec<u8>) -> Result<PluginInfo, PluginMgmtError> {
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

        let required_exports: Vec<String> = manifest
            .events
            .subscribe
            .iter()
            .map(|s| event_export_name(s.event()))
            .collect();
        let runtime = (self.executor_factory)(&manifest.plugin.id, wasm.clone(), &self.config);
        Self::probe(&self.config, runtime.as_ref(), &required_exports)
            .map_err(PluginMgmtError::Rejected)?;

        let id = manifest.plugin.id.clone();
        let target = self.root_dir.join(&id);

        // Hold the write lock across the collision check and the directory swap
        // so two concurrent installs of the same id cannot race. Admin installs
        // are rare; readers block only briefly.
        let mut plugins = self.write_plugins();
        if plugins.iter().any(|p| p.id == id) || target.exists() {
            return Err(PluginMgmtError::IdExists);
        }

        std::fs::create_dir_all(&self.root_dir).map_err(|e| PluginMgmtError::Io(e.to_string()))?;
        // Write to a temp dir then rename, so a crash mid-write never leaves a
        // half-written plugin discoverable.
        let tmp = tempfile::Builder::new()
            .prefix(".tmp-install-")
            .tempdir_in(&self.root_dir)
            .map_err(|e| PluginMgmtError::Io(e.to_string()))?;
        std::fs::write(tmp.path().join("plugin.toml"), manifest_toml)
            .map_err(|e| PluginMgmtError::Io(e.to_string()))?;
        std::fs::write(tmp.path().join(&manifest.plugin.entrypoint), &wasm)
            .map_err(|e| PluginMgmtError::Io(e.to_string()))?;
        let tmp_path = tmp.keep();
        if let Err(e) = std::fs::rename(&tmp_path, &target) {
            let _ = std::fs::remove_dir_all(&tmp_path);
            return Err(PluginMgmtError::Io(e.to_string()));
        }

        let loaded = LoadedPlugin {
            id: id.clone(),
            name: manifest.plugin.name.clone(),
            version: manifest.plugin.version.clone(),
            abi: manifest.plugin.abi,
            subscribe: manifest.events.priorities(),
            enabled: true,
            dir: target,
            runtime,
        };
        let info = loaded.info();
        plugins.push(loaded);
        Ok(info)
    }

    fn install_bundle(&self, zip: Vec<u8>) -> Result<PluginInfo, PluginMgmtError> {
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

        self.install(&manifest_toml, wasm)
    }

    fn remove(&self, id: &str) -> Result<(), PluginMgmtError> {
        let mut plugins = self.write_plugins();
        let pos = plugins
            .iter()
            .position(|p| p.id == id)
            .ok_or(PluginMgmtError::NotFound)?;
        let removed = plugins.remove(pos);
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
