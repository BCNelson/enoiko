//! WASM plugin runtime (Extism) — M0 walking skeleton.
//!
//! Plugins never run in the server process: each runs in a sandboxed worker
//! process ([`worker`]) reached through [`executor::PluginExecutor`].
//!
//! Compiled only under the `plugins` cargo feature. The application layer talks
//! to [`manager::ExtismPluginManager`] through the
//! [`crate::application::ports::plugin_ports::PluginDispatchPort`] trait, so the
//! Extism types here never leak past the infrastructure boundary.

pub mod decisions;
pub mod delivery_queue;
pub mod delivery_runner;
pub mod executor;
pub mod host_calls;
pub mod limits;
pub mod log_retention_service;
pub mod log_store;
pub mod manager;
pub mod manifest;
pub mod queue_monitor;
pub mod runtime;
pub mod scheduler;
pub mod settings;
pub mod worker;

pub use log_retention_service::PluginLogMaintenanceService;
pub use log_store::PluginLogStore;
pub use manager::ExtismPluginManager;

// `test` as well as the feature: its tests are its only items, so in a
// non-test build of the lib every import would be unused.
#[cfg(all(test, feature = "integration_tests"))]
mod delivery_queue_test;
// Also `test_utils`: it drives the `test.*` actions.
#[cfg(all(test, feature = "integration_tests", feature = "test_utils"))]
mod host_calls_test;
#[cfg(test)]
mod manager_test;
#[cfg(test)]
mod runtime_test;
#[cfg(all(test, feature = "integration_tests"))]
mod scheduling_test;
