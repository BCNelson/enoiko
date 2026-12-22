//! Scheduling state the delivery runner keeps in memory, per plugin: the fuel
//! bucket and the current minute's queue statistics.
//!
//! docs/plan/plugin-actions-and-permissions.md § Scheduling, § Queue metrics.
//!
//! - **The bucket** refills at `refill_per_s` up to `capacity`. The head of a
//!   plugin's queue starts only when the bucket holds `run_fuel`, which is
//!   reserved at the start; what the run did not use is refunded at the end.
//!   A run is therefore never cut short by the budget, only by its own
//!   `run_fuel`.
//! - **Per server, not durable.** A restart starts every bucket full. The
//!   budget is a rate limit, not a safety property, so that is harmless;
//!   with several instances each enforces its own.
//! - **No aging.** Priority order is the queue's (`ORDER BY priority DESC,
//!   created_at`); nothing here changes a waiting run's priority.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use super::limits::FuelLimits;
use crate::common::config::PluginConfig;

/// A token bucket of fuel.
#[derive(Debug, Clone)]
pub struct FuelBucket {
    level: u64,
    capacity: u64,
    refill_per_s: u64,
    at: Instant,
}

impl FuelBucket {
    /// A full bucket.
    pub fn new(capacity: u64, refill_per_s: u64, now: Instant) -> Self {
        Self {
            level: capacity,
            capacity,
            refill_per_s,
            at: now,
        }
    }

    fn refill(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.at);
        let added = (elapsed.as_secs_f64() * self.refill_per_s as f64) as u64;
        if added > 0 {
            self.level = self.level.saturating_add(added).min(self.capacity);
            self.at = now;
        }
    }

    /// The level now.
    pub fn level(&mut self, now: Instant) -> u64 {
        self.refill(now);
        self.level
    }

    /// Take `amount` if the bucket holds it.
    pub fn try_reserve(&mut self, amount: u64, now: Instant) -> bool {
        self.refill(now);
        if self.level >= amount {
            self.level -= amount;
            true
        } else {
            false
        }
    }

    /// Give back what a run reserved and did not use.
    pub fn refund(&mut self, amount: u64, now: Instant) {
        self.refill(now);
        self.level = self.level.saturating_add(amount).min(self.capacity);
    }

    /// How long until the bucket holds `amount`.
    pub fn time_until(&mut self, amount: u64, now: Instant) -> Duration {
        self.refill(now);
        if self.level >= amount {
            return Duration::ZERO;
        }
        let missing = (amount - self.level) as f64;
        Duration::from_secs_f64(missing / self.refill_per_s.max(1) as f64)
    }

    /// Apply new settings, keeping the level (capped to the new capacity).
    pub fn reconfigure(&mut self, capacity: u64, refill_per_s: u64, now: Instant) {
        self.refill(now);
        self.capacity = capacity;
        self.refill_per_s = refill_per_s;
        self.level = self.level.min(capacity);
    }
}

/// Why the head of a plugin's queue was ready but did not start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Blocked {
    Fuel,
    Concurrency,
}

impl Blocked {
    pub fn as_str(self) -> &'static str {
        match self {
            Blocked::Fuel => "fuel",
            Blocked::Concurrency => "concurrency",
        }
    }
}

/// Largest number of wait samples kept per minute; beyond it, samples are
/// thinned (every other one dropped), which keeps percentiles honest enough
/// at a bounded cost.
const MAX_WAIT_SAMPLES: usize = 4096;

/// One plugin's statistics for the minute being collected.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MinuteStats {
    pub runs: u64,
    pub fuel_used: u64,
    pub fuel_blocked: Duration,
    pub concurrency_blocked: Duration,
    pub max_depth: i64,
    pub max_bytes: i64,
    waits_ms: Vec<u64>,
}

impl MinuteStats {
    pub fn record_wait(&mut self, wait: Duration) {
        if self.waits_ms.len() >= MAX_WAIT_SAMPLES {
            let mut keep = false;
            self.waits_ms.retain(|_| {
                keep = !keep;
                keep
            });
        }
        self.waits_ms.push(wait.as_millis() as u64);
    }

    pub fn record_blocked(&mut self, why: Blocked, d: Duration) {
        match why {
            Blocked::Fuel => self.fuel_blocked += d,
            Blocked::Concurrency => self.concurrency_blocked += d,
        }
    }

    pub fn observe_depth(&mut self, depth: i64, bytes: i64) {
        self.max_depth = self.max_depth.max(depth);
        self.max_bytes = self.max_bytes.max(bytes);
    }

    /// The `p`th percentile (0..=100) of the waits recorded, in ms.
    pub fn wait_percentile_ms(&self, p: u8) -> Option<u64> {
        if self.waits_ms.is_empty() {
            return None;
        }
        let mut v = self.waits_ms.clone();
        v.sort_unstable();
        let rank = ((p.min(100) as f64 / 100.0) * (v.len() - 1) as f64).round() as usize;
        Some(v[rank])
    }

    pub fn is_empty(&self) -> bool {
        *self == MinuteStats::default()
    }
}

/// Every plugin's scheduling state.
#[derive(Debug, Default)]
pub struct SchedulerState {
    pub buckets: HashMap<String, FuelBucket>,
    pub stats: HashMap<String, MinuteStats>,
    /// Since when each plugin's head has been held back, and why. The
    /// time is charged to its stats as it accrues.
    blocked: HashMap<String, (Blocked, Instant)>,
    /// Each plugin's last sampled backlog depth (queued + retrying).
    pub depths: HashMap<String, i64>,
    /// Each plugin's effective fuel and concurrency limits, published by the
    /// manager whenever they change. Absent: the instance defaults.
    limits: HashMap<String, FuelLimits>,
    /// Runs in progress per plugin, for its `max_concurrent`.
    running: HashMap<String, u32>,
}

impl SchedulerState {
    /// Use `limits` for the plugin from now on. Its bucket keeps its level
    /// (cut to the new capacity) and refills at the new rate.
    pub fn set_limits(&mut self, plugin_id: &str, limits: FuelLimits, now: Instant) {
        if let Some(b) = self.buckets.get_mut(plugin_id) {
            b.reconfigure(limits.capacity, limits.refill_per_s, now);
        }
        self.limits.insert(plugin_id.to_string(), limits);
    }

    /// The plugin's limits: as published, else the instance defaults.
    pub fn limits_of(&self, plugin_id: &str, cfg: &PluginConfig) -> FuelLimits {
        self.limits
            .get(plugin_id)
            .copied()
            .unwrap_or_else(|| FuelLimits::defaults(cfg))
    }

    /// The plugin's bucket, made with its limits on first use.
    pub fn bucket_for(
        &mut self,
        plugin_id: &str,
        cfg: &PluginConfig,
        now: Instant,
    ) -> &mut FuelBucket {
        let l = self.limits_of(plugin_id, cfg);
        self.bucket(plugin_id, l.capacity, l.refill_per_s, now)
    }

    /// The bucket's refill rate, as configured (for alerts and the admin).
    pub fn refill_of(&self, plugin_id: &str, cfg: &PluginConfig) -> u64 {
        self.limits_of(plugin_id, cfg).refill_per_s
    }

    pub fn running(&self, plugin_id: &str) -> u32 {
        self.running.get(plugin_id).copied().unwrap_or(0)
    }

    pub fn begin_run(&mut self, plugin_id: &str) {
        *self.running.entry(plugin_id.to_string()).or_default() += 1;
    }

    pub fn end_run(&mut self, plugin_id: &str) {
        if let Some(n) = self.running.get_mut(plugin_id) {
            *n = n.saturating_sub(1);
        }
    }

    pub fn bucket(
        &mut self,
        plugin_id: &str,
        capacity: u64,
        refill: u64,
        now: Instant,
    ) -> &mut FuelBucket {
        self.buckets
            .entry(plugin_id.to_string())
            .or_insert_with(|| FuelBucket::new(capacity, refill, now))
    }

    pub fn stats(&mut self, plugin_id: &str) -> &mut MinuteStats {
        self.stats.entry(plugin_id.to_string()).or_default()
    }

    /// The plugin's head is held back for `why` as of `now` (or, with
    /// `None`, is not held back). Charges the time since the last call.
    pub fn set_blocked(&mut self, plugin_id: &str, why: Option<Blocked>, now: Instant) {
        if let Some((prev, since)) = self.blocked.remove(plugin_id) {
            let d = now.saturating_duration_since(since);
            self.stats(plugin_id).record_blocked(prev, d);
        }
        if let Some(why) = why {
            self.blocked.insert(plugin_id.to_string(), (why, now));
        }
    }

    /// What the plugin's head is held back by, if anything.
    pub fn blocked_on(&self, plugin_id: &str) -> Option<Blocked> {
        self.blocked.get(plugin_id).map(|(w, _)| *w)
    }

    /// Hand over the minute's stats and start a new minute. Time blocked so
    /// far is charged first, so a long block is split across minutes.
    pub fn take_minute(&mut self, now: Instant) -> HashMap<String, MinuteStats> {
        let blocked: Vec<(String, Blocked)> = self
            .blocked
            .iter()
            .map(|(k, (w, _))| (k.clone(), *w))
            .collect();
        for (id, why) in blocked {
            self.set_blocked(&id, Some(why), now);
        }
        std::mem::take(&mut self.stats)
    }

    /// Forget a plugin that is gone.
    pub fn forget(&mut self, plugin_id: &str) {
        self.buckets.remove(plugin_id);
        self.blocked.remove(plugin_id);
        self.limits.remove(plugin_id);
    }
}

/// What the fuel-starvation alert suggests: the refill rate that would keep
/// up with the observed load, with 20 % headroom.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FuelSuggestion {
    /// The rate that would keep up.
    pub ideal_per_s: u64,
    /// The instance ceiling.
    pub ceiling_per_s: u64,
    /// `min(ideal, ceiling)`: what applying the suggestion would set.
    pub suggested_per_s: u64,
    /// Share of the observed load the suggested rate covers, 0..=100.
    pub coverage_pct: u8,
}

impl FuelSuggestion {
    /// From the window's totals: fuel used and runs, and runs enqueued
    /// over `window`.
    pub fn compute(
        fuel_used: u64,
        runs: u64,
        enqueued: u64,
        window: Duration,
        ceiling_per_s: u64,
    ) -> Option<Self> {
        if runs == 0 || enqueued == 0 || window.is_zero() {
            return None;
        }
        // fuel per run × arrivals per second × 1.2, in integers so equal
        // inputs always give the same number:
        //   (fuel_used / runs) × (enqueued / window_s) × 12/10
        let num = fuel_used as u128 * enqueued as u128 * 12 * 1000;
        let den = (runs as u128 * window.as_millis().max(1) * 10).max(1);
        let ideal = num.div_ceil(den).min(u64::MAX as u128) as u64;
        let suggested = ideal.min(ceiling_per_s);
        let coverage = if ideal == 0 {
            100
        } else {
            ((suggested as f64 / ideal as f64) * 100.0)
                .floor()
                .min(100.0) as u8
        };
        Some(Self {
            ideal_per_s: ideal,
            ceiling_per_s,
            suggested_per_s: suggested,
            coverage_pct: coverage,
        })
    }

    /// The ceiling is below what the load needs.
    pub fn is_capped(&self) -> bool {
        self.ideal_per_s > self.ceiling_per_s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Step 5: an admin's limit change reaches a bucket that already exists
    // (it is made once, on first use), and a plugin without published
    // limits uses the instance defaults. Before per-plugin limits every
    // bucket used the instance config, so a raised refill had no effect
    // until restart.
    #[test]
    fn published_limits_reconfigure_the_existing_bucket() {
        let cfg = PluginConfig::default();
        let t0 = Instant::now();
        let mut st = SchedulerState::default();
        assert_eq!(st.limits_of("p", &cfg), FuelLimits::defaults(&cfg));
        let full = st.bucket_for("p", &cfg, t0).level(t0);
        assert_eq!(full, cfg.fuel_capacity);

        let small = FuelLimits {
            run_fuel: 10,
            capacity: 100,
            refill_per_s: 7,
            max_concurrent: 2,
        };
        st.set_limits("p", small, t0);
        assert_eq!(
            st.bucket_for("p", &cfg, t0).level(t0),
            100,
            "cut to the new capacity"
        );
        assert_eq!(st.refill_of("p", &cfg), 7);

        st.begin_run("p");
        st.begin_run("p");
        assert_eq!(st.running("p"), 2);
        st.end_run("p");
        st.end_run("p");
        st.end_run("p");
        assert_eq!(st.running("p"), 0, "never underflows");

        st.forget("p");
        assert_eq!(st.limits_of("p", &cfg), FuelLimits::defaults(&cfg));
    }

    #[test]
    fn a_run_starts_only_with_a_full_run_of_fuel_and_unused_fuel_comes_back() {
        let t0 = Instant::now();
        let mut b = FuelBucket::new(100, 10, t0);
        assert!(b.try_reserve(60, t0));
        assert!(!b.try_reserve(60, t0), "40 left, a run needs 60");
        assert_eq!(b.time_until(60, t0), Duration::from_secs(2));
        // The run used 10 of its 60: 50 back.
        b.refund(50, t0);
        assert_eq!(b.level(t0), 90);
        // Refill never passes the capacity.
        assert_eq!(b.level(t0 + Duration::from_secs(60)), 100);
    }

    #[test]
    fn refill_is_continuous() {
        let t0 = Instant::now();
        let mut b = FuelBucket::new(1000, 100, t0);
        assert!(b.try_reserve(1000, t0));
        assert_eq!(b.level(t0 + Duration::from_millis(500)), 50);
        assert!(b.try_reserve(50, t0 + Duration::from_millis(500)));
        assert!(!b.try_reserve(1, t0 + Duration::from_millis(500)));
    }

    #[test]
    fn blocked_time_is_charged_to_its_cause_and_split_across_minutes() {
        let t0 = Instant::now();
        let mut s = SchedulerState::default();
        s.set_blocked("p", Some(Blocked::Fuel), t0);
        let m1 = s.take_minute(t0 + Duration::from_secs(40));
        assert_eq!(m1["p"].fuel_blocked, Duration::from_secs(40));
        s.set_blocked(
            "p",
            Some(Blocked::Concurrency),
            t0 + Duration::from_secs(50),
        );
        s.set_blocked("p", None, t0 + Duration::from_secs(55));
        let m2 = s.take_minute(t0 + Duration::from_secs(60));
        assert_eq!(
            m2["p"].fuel_blocked,
            Duration::from_secs(10),
            "still blocked into minute 2"
        );
        assert_eq!(m2["p"].concurrency_blocked, Duration::from_secs(5));
    }

    #[test]
    fn wait_percentiles() {
        let mut m = MinuteStats::default();
        assert_eq!(m.wait_percentile_ms(95), None);
        for ms in 1..=100 {
            m.record_wait(Duration::from_millis(ms));
        }
        assert_eq!(m.wait_percentile_ms(50), Some(51));
        assert_eq!(m.wait_percentile_ms(95), Some(95));
        assert_eq!(m.wait_percentile_ms(100), Some(100));
    }

    #[test]
    fn the_suggestion_tells_the_truth_when_the_ceiling_is_too_low() {
        // 10 runs used 1e9 fuel (1e8 each); 600 arrived over 60 s (10/s).
        // Ideal: 1e8 × 10 × 1.2 = 1.2e9/s.
        let s = FuelSuggestion::compute(
            1_000_000_000,
            10,
            600,
            Duration::from_secs(60),
            10_000_000_000,
        )
        .unwrap();
        assert_eq!(s.ideal_per_s, 1_200_000_000);
        assert_eq!(s.suggested_per_s, 1_200_000_000);
        assert_eq!(s.coverage_pct, 100);
        assert!(!s.is_capped());

        // A ceiling below the ideal: the suggestion is the ceiling, and it
        // says what share of the load that covers.
        let s =
            FuelSuggestion::compute(1_000_000_000, 10, 600, Duration::from_secs(60), 600_000_000)
                .unwrap();
        assert_eq!(s.ideal_per_s, 1_200_000_000);
        assert_eq!(s.suggested_per_s, 600_000_000);
        assert_eq!(s.coverage_pct, 50);
        assert!(s.is_capped());

        assert!(FuelSuggestion::compute(0, 0, 5, Duration::from_secs(60), 1).is_none());
    }
}
