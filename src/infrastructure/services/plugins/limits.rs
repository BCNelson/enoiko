//! Per-plugin limits (docs/plan/plugin-actions-and-permissions.md § Limits).
//!
//! Every limit has three sources and a ceiling. The effective value is the
//! admin's override, else the author's recommendation (`[limits]` in the
//! manifest), else the instance default, and is then **capped at the
//! instance ceiling**. Nothing a plugin or an admin writes can exceed it.
//!
//! The effective values reach their users in three ways:
//! - the run (memory, fuel, timeout) through a per-plugin copy of
//!   [`PluginConfig`] ([`PluginLimits::apply_to`]), which is what the runtime
//!   and the worker already read;
//! - the scheduler (fuel bucket, concurrency) through
//!   [`super::scheduler::SchedulerState::set_limits`];
//! - host calls (in-flight cap, action timeout) through the run's
//!   [`super::host_calls::RunScope`].

use std::collections::BTreeMap;

use crate::application::ports::plugin_ports::LimitInfo;
use crate::common::config::PluginConfig;

/// Limit values by key, as a manifest or an override writes them.
pub type LimitValues = BTreeMap<String, u64>;

/// One limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitKey {
    /// Wasm memory, in 64 KiB pages.
    MemoryPages,
    /// Fuel one run may spend (plugin compute; time in host calls is free).
    RunFuel,
    /// Wall clock for the whole run, host calls included.
    RunTimeoutMs,
    /// One action's execution, from its start.
    ActionTimeoutMs,
    /// The fuel bucket's refill rate.
    FuelRefillPerS,
    /// The fuel bucket's size; never below `run_fuel`.
    FuelCapacity,
    /// Simultaneous runs of this plugin.
    MaxConcurrent,
    /// This plugin's calls pending or running at once.
    MaxInflight,
}

impl LimitKey {
    pub const ALL: [LimitKey; 8] = [
        LimitKey::MemoryPages,
        LimitKey::RunFuel,
        LimitKey::RunTimeoutMs,
        LimitKey::ActionTimeoutMs,
        LimitKey::FuelRefillPerS,
        LimitKey::FuelCapacity,
        LimitKey::MaxConcurrent,
        LimitKey::MaxInflight,
    ];

    /// The manifest and API name.
    pub fn name(self) -> &'static str {
        match self {
            LimitKey::MemoryPages => "memory_pages",
            LimitKey::RunFuel => "run_fuel",
            LimitKey::RunTimeoutMs => "run_timeout_ms",
            LimitKey::ActionTimeoutMs => "action_timeout_ms",
            LimitKey::FuelRefillPerS => "fuel_refill_per_s",
            LimitKey::FuelCapacity => "fuel_capacity",
            LimitKey::MaxConcurrent => "max_concurrent",
            LimitKey::MaxInflight => "max_inflight",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.name() == name)
    }

    /// The instance default, used when neither the admin nor the author set one.
    pub fn default_in(self, cfg: &PluginConfig) -> u64 {
        match self {
            LimitKey::MemoryPages => cfg.max_memory_pages as u64,
            LimitKey::RunFuel => cfg.run_fuel,
            LimitKey::RunTimeoutMs => cfg.invocation_timeout_ms,
            LimitKey::ActionTimeoutMs => cfg.action_timeout_ms,
            LimitKey::FuelRefillPerS => cfg.fuel_refill_per_s,
            LimitKey::FuelCapacity => cfg.fuel_capacity,
            LimitKey::MaxConcurrent => cfg.max_concurrent_per_plugin as u64,
            LimitKey::MaxInflight => cfg.max_inflight as u64,
        }
    }

    /// The most any plugin may have. One plugin's runs can never exceed the
    /// instance-wide slot count, so that is `max_concurrent`'s ceiling.
    pub fn ceiling_in(self, cfg: &PluginConfig) -> u64 {
        let c = &cfg.limit_ceilings;
        match self {
            LimitKey::MemoryPages => c.memory_pages as u64,
            LimitKey::RunFuel => c.run_fuel,
            LimitKey::RunTimeoutMs => c.run_timeout_ms,
            LimitKey::ActionTimeoutMs => c.action_timeout_ms,
            LimitKey::FuelRefillPerS => cfg.fuel_refill_max_per_s,
            LimitKey::FuelCapacity => c.fuel_capacity,
            LimitKey::MaxConcurrent => cfg.max_concurrent_invocations.max(1) as u64,
            LimitKey::MaxInflight => c.max_inflight as u64,
        }
    }

    /// The setting that raises the ceiling, for the admin who hits it.
    pub fn ceiling_setting(self) -> &'static str {
        match self {
            LimitKey::MemoryPages => "OXICLOUD_PLUGIN_LIMIT_MAX_MEMORY_PAGES",
            LimitKey::RunFuel => "OXICLOUD_PLUGIN_LIMIT_MAX_RUN_FUEL",
            LimitKey::RunTimeoutMs => "OXICLOUD_PLUGIN_LIMIT_MAX_RUN_TIMEOUT_MS",
            LimitKey::ActionTimeoutMs => "OXICLOUD_PLUGIN_LIMIT_MAX_ACTION_TIMEOUT_MS",
            LimitKey::FuelRefillPerS => "OXICLOUD_PLUGIN_FUEL_REFILL_MAX_PER_S",
            LimitKey::FuelCapacity => "OXICLOUD_PLUGIN_LIMIT_MAX_FUEL_CAPACITY",
            LimitKey::MaxConcurrent => "OXICLOUD_PLUGIN_MAX_CONCURRENT_INVOCATIONS",
            LimitKey::MaxInflight => "OXICLOUD_PLUGIN_LIMIT_MAX_INFLIGHT",
        }
    }
}

/// One plugin's effective limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PluginLimits {
    pub memory_pages: u32,
    pub run_fuel: u64,
    pub run_timeout_ms: u64,
    pub action_timeout_ms: u64,
    pub fuel_refill_per_s: u64,
    pub fuel_capacity: u64,
    pub max_concurrent: u32,
    pub max_inflight: u32,
}

/// The part of [`PluginLimits`] the scheduler needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FuelLimits {
    pub run_fuel: u64,
    pub capacity: u64,
    pub refill_per_s: u64,
    pub max_concurrent: u32,
}

impl FuelLimits {
    /// The instance defaults, for a plugin with nothing published yet.
    pub fn defaults(cfg: &PluginConfig) -> Self {
        PluginLimits::defaults(cfg).fuel()
    }
}

impl PluginLimits {
    /// Instance defaults, capped (a default above its ceiling is the ceiling).
    pub fn defaults(cfg: &PluginConfig) -> Self {
        resolve(cfg, &LimitValues::new(), &LimitValues::new()).0
    }

    fn set(&mut self, key: LimitKey, v: u64) {
        let small = |v: u64| u32::try_from(v).unwrap_or(u32::MAX);
        match key {
            LimitKey::MemoryPages => self.memory_pages = small(v),
            LimitKey::RunFuel => self.run_fuel = v,
            LimitKey::RunTimeoutMs => self.run_timeout_ms = v,
            LimitKey::ActionTimeoutMs => self.action_timeout_ms = v,
            LimitKey::FuelRefillPerS => self.fuel_refill_per_s = v,
            LimitKey::FuelCapacity => self.fuel_capacity = v,
            LimitKey::MaxConcurrent => self.max_concurrent = small(v),
            LimitKey::MaxInflight => self.max_inflight = small(v),
        }
    }

    /// `cfg` with this plugin's run limits in place: what the runtime and
    /// the worker read.
    pub fn apply_to(&self, cfg: &PluginConfig) -> PluginConfig {
        let mut c = cfg.clone();
        c.max_memory_pages = self.memory_pages;
        c.run_fuel = self.run_fuel;
        c.invocation_timeout_ms = self.run_timeout_ms;
        c.fuel_refill_per_s = self.fuel_refill_per_s;
        c.fuel_capacity = self.fuel_capacity;
        c
    }

    pub fn fuel(&self) -> FuelLimits {
        FuelLimits {
            run_fuel: self.run_fuel,
            capacity: self.fuel_capacity,
            refill_per_s: self.fuel_refill_per_s,
            max_concurrent: self.max_concurrent,
        }
    }
}

/// The effective limits, and per key where each came from.
pub fn resolve(
    cfg: &PluginConfig,
    recommended: &LimitValues,
    overrides: &LimitValues,
) -> (PluginLimits, Vec<LimitInfo>) {
    let mut limits = PluginLimits {
        memory_pages: 0,
        run_fuel: 0,
        run_timeout_ms: 0,
        action_timeout_ms: 0,
        fuel_refill_per_s: 0,
        fuel_capacity: 0,
        max_concurrent: 0,
        max_inflight: 0,
    };
    let mut infos = Vec::with_capacity(LimitKey::ALL.len());
    for key in LimitKey::ALL {
        let default = key.default_in(cfg);
        let ceiling = key.ceiling_in(cfg).max(1);
        let rec = recommended.get(key.name()).copied();
        let over = overrides.get(key.name()).copied();
        let wanted = over.or(rec).unwrap_or(default).max(1);
        let effective = wanted.min(ceiling);
        limits.set(key, effective);
        infos.push(LimitInfo {
            key: key.name().to_string(),
            default,
            recommended: rec,
            override_value: over,
            ceiling,
            effective,
            capped: wanted > ceiling,
            ceiling_setting: key.ceiling_setting().to_string(),
            // An upgrade may raise its recommendation past an override set
            // earlier. The override stays in force; the admin is told.
            below_recommendation: matches!((over, rec), (Some(o), Some(r)) if o < r),
        });
    }
    // A bucket smaller than one run could never start one.
    if limits.fuel_capacity < limits.run_fuel {
        limits.fuel_capacity = limits.run_fuel;
        if let Some(info) = infos
            .iter_mut()
            .find(|i| i.key == LimitKey::FuelCapacity.name())
        {
            info.effective = limits.run_fuel;
        }
    }
    (limits, infos)
}

/// Check admin overrides: known keys, at least 1. Values above the ceiling
/// are accepted and capped, so the admin sees "capped" rather than an error.
pub fn validate_overrides(values: &LimitValues) -> Result<(), String> {
    for (k, v) in values {
        if LimitKey::parse(k).is_none() {
            return Err(format!("unknown limit '{k}'"));
        }
        if *v == 0 {
            return Err(format!("limit '{k}' must be at least 1"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> PluginConfig {
        PluginConfig::default()
    }

    fn values(v: &[(&str, u64)]) -> LimitValues {
        v.iter().map(|(k, v)| (k.to_string(), *v)).collect()
    }

    fn info<'a>(infos: &'a [LimitInfo], key: &str) -> &'a LimitInfo {
        infos.iter().find(|i| i.key == key).unwrap()
    }

    #[test]
    fn override_beats_recommendation_beats_default() {
        let cfg = cfg();
        let (l, _) = resolve(&cfg, &LimitValues::new(), &LimitValues::new());
        assert_eq!(l.run_fuel, cfg.run_fuel);
        let (l, _) = resolve(&cfg, &values(&[("run_fuel", 5_000)]), &LimitValues::new());
        assert_eq!(l.run_fuel, 5_000);
        let (l, _) = resolve(
            &cfg,
            &values(&[("run_fuel", 5_000)]),
            &values(&[("run_fuel", 7_000)]),
        );
        assert_eq!(l.run_fuel, 7_000);
    }

    #[test]
    fn nothing_exceeds_the_ceiling_and_the_cap_is_reported() {
        // Neither an author nor an admin can go past the instance ceiling;
        // when one asks to, the report says so rather than silently capping.
        let cfg = cfg();
        let ceiling = cfg.limit_ceilings.memory_pages as u64;
        let (l, infos) = resolve(
            &cfg,
            &values(&[("memory_pages", ceiling * 10)]),
            &LimitValues::new(),
        );
        assert_eq!(l.memory_pages as u64, ceiling);
        let i = info(&infos, "memory_pages");
        assert!(i.capped);
        assert_eq!(i.effective, ceiling);
        assert_eq!(i.ceiling_setting, "OXICLOUD_PLUGIN_LIMIT_MAX_MEMORY_PAGES");

        let (l, _) = resolve(
            &cfg,
            &LimitValues::new(),
            &values(&[("max_concurrent", 10_000)]),
        );
        assert_eq!(
            l.max_concurrent as usize, cfg.max_concurrent_invocations,
            "one plugin never gets more slots than the instance has"
        );
    }

    #[test]
    fn capacity_is_never_below_one_run() {
        let (l, infos) = resolve(
            &cfg(),
            &values(&[("run_fuel", 9_000), ("fuel_capacity", 10)]),
            &LimitValues::new(),
        );
        assert_eq!(l.fuel_capacity, 9_000);
        assert_eq!(info(&infos, "fuel_capacity").effective, 9_000);
    }

    #[test]
    fn an_override_below_a_raised_recommendation_is_flagged() {
        let (_, infos) = resolve(
            &cfg(),
            &values(&[("run_timeout_ms", 60_000)]),
            &values(&[("run_timeout_ms", 10_000)]),
        );
        let i = info(&infos, "run_timeout_ms");
        assert_eq!(i.effective, 10_000, "the override stays in force");
        assert!(i.below_recommendation);
    }

    #[test]
    fn overrides_are_known_keys_of_at_least_one() {
        assert!(validate_overrides(&values(&[("run_fuel", 1)])).is_ok());
        assert!(validate_overrides(&values(&[("cpu", 1)])).is_err());
        assert!(validate_overrides(&values(&[("run_fuel", 0)])).is_err());
    }

    #[test]
    fn apply_to_puts_the_run_limits_into_the_config() {
        let (l, _) = resolve(
            &cfg(),
            &values(&[("run_timeout_ms", 1_234), ("memory_pages", 32)]),
            &LimitValues::new(),
        );
        let c = l.apply_to(&cfg());
        assert_eq!(c.invocation_timeout_ms, 1_234);
        assert_eq!(c.max_memory_pages, 32);
    }
}
