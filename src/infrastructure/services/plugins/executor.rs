//! The seam between the plugin manager and whatever actually runs a plugin.
//!
//! The manager only needs three things from a loaded plugin: "can it load?",
//! "run this event", and "free memory if idle". [`PluginExecutor`] is exactly
//! that, so the manager does not care whether the WASM runs in this process or
//! in a sandboxed worker.
//!
//! - **Production** uses [`super::worker::WorkerExecutor`]: every plugin runs in
//!   a separate, locked-down process (docs/plan/plugin-actions-and-permissions.md
//!   § Plugins in the default build, and process isolation). There is
//!   deliberately no configuration that runs plugins in the server process.
//! - **Unit tests** use [`InProcessExecutor`], because a unit-test binary has no
//!   `plugin-worker` entry point to spawn. The worker path has its own
//!   integration test (`tests/plugin_worker.rs`), which spawns the real binary.

use std::sync::Arc;
use std::time::Duration;

use super::runtime::{HostBridge, InvokeOutcome, InvokeResult, PluginRuntime};
use crate::common::config::PluginConfig;

/// Runs one loaded plugin. Every method is synchronous and may block: the
/// manager calls them from the blocking pool (dispatch) or during startup and
/// admin installs.
pub trait PluginExecutor: Send + Sync {
    /// Compile the module, check its ABI, and check that every
    /// `required_exports` symbol exists.
    fn check_loadable(&self, cfg: &PluginConfig, required_exports: &[String]) -> InvokeOutcome;

    /// Run one event handler (`export`) with `input_json`. `host` answers
    /// the plugin's v1 host calls for this run.
    fn invoke(
        &self,
        cfg: &PluginConfig,
        export: &str,
        invocation_id: &str,
        input_json: &str,
        host: Arc<dyn HostBridge>,
    ) -> InvokeResult;

    /// Release what an idle plugin holds (a compiled module, or a worker
    /// process). Returns whether anything was released. The next invocation
    /// rebuilds it transparently.
    fn evict_if_idle(&self, ttl: Duration) -> bool;
}

/// Builds the executor for one plugin from its id, wasm bytes and the plugin
/// configuration. The manager calls it at discovery and at install.
pub type ExecutorFactory =
    Arc<dyn Fn(&str, Vec<u8>, &PluginConfig) -> Arc<dyn PluginExecutor> + Send + Sync>;

/// Runs the plugin in this process. **Tests only**; see the module docs.
pub struct InProcessExecutor(PluginRuntime);

impl InProcessExecutor {
    pub fn new(plugin_id: impl Into<String>, wasm_bytes: Vec<u8>) -> Self {
        Self(PluginRuntime::new(plugin_id, wasm_bytes))
    }

    /// An [`ExecutorFactory`] producing in-process executors.
    pub fn factory() -> ExecutorFactory {
        Arc::new(|id, wasm, _cfg| Arc::new(InProcessExecutor::new(id, wasm)))
    }
}

impl PluginExecutor for InProcessExecutor {
    fn check_loadable(&self, cfg: &PluginConfig, required_exports: &[String]) -> InvokeOutcome {
        self.0.check_loadable(cfg, required_exports)
    }

    fn invoke(
        &self,
        cfg: &PluginConfig,
        export: &str,
        invocation_id: &str,
        input_json: &str,
        host: Arc<dyn HostBridge>,
    ) -> InvokeResult {
        self.0
            .invoke_with_host(cfg, export, invocation_id, input_json, host)
    }

    fn evict_if_idle(&self, ttl: Duration) -> bool {
        self.0.evict_if_idle(ttl)
    }
}
