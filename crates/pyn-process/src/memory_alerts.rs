//! Warn-only memory alerts, in addition to the Memory Guardian's limits:
//! - projects without `max_memory_mb` are flagged when one app uses a large share of the machine's RAM;
//! - any project is flagged when its memory keeps rising for a long stretch (a likely leak).
//!
//! Alerts never restart or kill anything; they are logged (rate-limited) and shown in status output.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// One memory sample per instance every this often feeds the leak detector.
pub const LEAK_SAMPLE_INTERVAL: Duration = Duration::from_secs(300);
/// The same alert is written to the daemon log at most this often.
const ALERT_LOG_INTERVAL: Duration = Duration::from_secs(1800);
/// Growth below both of these is normal fluctuation, not a leak.
const LEAK_MIN_GROWTH_MB: f64 = 50.0;
const LEAK_MIN_GROWTH_RATIO: f64 = 0.10;

/// Global alert settings (from `config.yaml`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AlertSettings {
    /// Share of total RAM (0-100) above which a project without `max_memory_mb` is flagged; 0 = off.
    pub default_warn_percent: f64,
    /// Samples in the leak window (a multiple of 4); 0 = leak detection off.
    pub leak_samples: usize,
}

impl AlertSettings {
    pub fn new(default_warn_percent: f64, leak_window_minutes: u64) -> Self {
        let per_sample = LEAK_SAMPLE_INTERVAL.as_secs() / 60;
        let samples = (leak_window_minutes / per_sample) as usize;
        // Quarters are compared, so the window holds a multiple of 4 samples (at least 4).
        let leak_samples = if leak_window_minutes == 0 { 0 } else { (samples / 4).max(1) * 4 };
        Self { default_warn_percent, leak_samples }
    }

    fn leak_window_minutes(&self) -> u64 {
        self.leak_samples as u64 * LEAK_SAMPLE_INTERVAL.as_secs() / 60
    }

    /// Growth right after a start (JVM heap sizing, caches and pools filling) is normal, so the leak
    /// history only starts one full window after the instance started.
    fn leak_warmup(&self) -> Duration {
        LEAK_SAMPLE_INTERVAL * self.leak_samples as u32
    }
}

/// Memory history of the current instance of one project.
#[derive(Debug, Default)]
pub struct MemoryTrend {
    instance_id: Option<u64>,
    first_seen: Option<Instant>,
    samples: VecDeque<f64>,
    last_sample: Option<Instant>,
}

impl MemoryTrend {
    /// Adds a sample when one is due and the instance is past `warmup`. A new instance starts a fresh history.
    pub fn record(&mut self, instance_id: u64, memory_mb: f64, now: Instant, capacity: usize, warmup: Duration) {
        if self.instance_id != Some(instance_id) {
            *self = Self { instance_id: Some(instance_id), first_seen: Some(now), ..Self::default() };
        }
        if capacity == 0 || self.first_seen.is_some_and(|t| now.duration_since(t) < warmup) {
            return;
        }
        let due = self.last_sample.is_none_or(|t| now.duration_since(t) >= LEAK_SAMPLE_INTERVAL);
        if !due {
            return;
        }
        self.last_sample = Some(now);
        self.samples.push_back(memory_mb);
        while self.samples.len() > capacity {
            self.samples.pop_front();
        }
    }

    /// `(first quarter average, last quarter average)` when the full window shows steady growth.
    pub fn steady_growth(&self, capacity: usize) -> Option<(f64, f64)> {
        if capacity < 4 || self.samples.len() < capacity {
            return None;
        }
        let samples: Vec<f64> = self.samples.iter().copied().collect();
        steady_growth(&samples)
    }
}

/// Splits the samples into four quarters and reports growth only when every quarter's average is
/// higher than the previous one and the total rise is significant. Averaging quarters keeps the
/// normal saw-tooth of garbage-collected runtimes (Node, Java, Python) from looking like a leak.
pub fn steady_growth(samples: &[f64]) -> Option<(f64, f64)> {
    let quarter = samples.len() / 4;
    if quarter == 0 {
        return None;
    }
    let averages: Vec<f64> = samples
        .chunks(quarter)
        .take(4)
        .map(|chunk| chunk.iter().sum::<f64>() / chunk.len() as f64)
        .collect();
    let rising = averages.windows(2).all(|pair| pair[1] > pair[0]);
    let (first, last) = (averages[0], averages[3]);
    let significant = last - first >= LEAK_MIN_GROWTH_MB.max(first * LEAK_MIN_GROWTH_RATIO);
    (rising && significant).then_some((first, last))
}

/// One memory reading of an instance.
#[derive(Debug, Clone, Copy)]
pub struct Sample {
    pub instance_id: u64,
    pub memory_mb: f64,
    pub total_ram_mb: f64,
    pub now: Instant,
}

/// Kinds of loggable alert, as bits: a kind that was not logged yet is logged at once.
const KIND_HIGH_SHARE: u8 = 1;
const KIND_LEAK: u8 = 2;

/// Alert state of one project's current instance.
#[derive(Debug, Default)]
pub struct MemoryAlerts {
    pub trend: MemoryTrend,
    /// Shown in `pyn list` / `pyn info` / the GUI while the instance runs.
    pub current: Option<String>,
    logged_at: Option<Instant>,
    /// Loggable alert kinds active at the last log line.
    logged_kinds: u8,
}

impl MemoryAlerts {
    /// Updates the alert for a new measurement. Returns the text to log, if it is due: when an alert
    /// kind first appears, and then at most every `ALERT_LOG_INTERVAL` while it lasts.
    ///
    /// `max_memory_mb`/`warning_threshold` are the project's own limit: such projects are already
    /// warned by the guardian, so their high-memory alert is only displayed here, not logged again.
    pub fn update(
        &mut self,
        settings: &AlertSettings,
        sample: Sample,
        max_memory_mb: Option<f64>,
        warning_threshold: f64,
    ) -> Option<String> {
        let Sample { instance_id, memory_mb, total_ram_mb, now } = sample;
        let mut shown = Vec::new();
        let mut loggable = Vec::new();
        let mut kinds = 0u8;

        match max_memory_mb {
            Some(limit) if memory_mb >= limit * warning_threshold => {
                shown.push(format!("High memory: {:.0} of {:.0} MB limit", memory_mb, limit));
            }
            Some(_) => {}
            None if settings.default_warn_percent > 0.0 && total_ram_mb > 0.0 => {
                let percent = memory_mb / total_ram_mb * 100.0;
                if percent >= settings.default_warn_percent {
                    let text = format!(
                        "High memory: {:.0} MB ({:.0}% of {:.0} MB RAM); set max_memory_mb to let PYN act on it",
                        memory_mb, percent, total_ram_mb
                    );
                    loggable.push(text.clone());
                    shown.push(text);
                    kinds |= KIND_HIGH_SHARE;
                }
            }
            None => {}
        }

        if settings.leak_samples > 0 {
            self.trend.record(instance_id, memory_mb, now, settings.leak_samples, settings.leak_warmup());
            if let Some((from, to)) = self.trend.steady_growth(settings.leak_samples) {
                let text = format!(
                    "Memory keeps growing: {:.0} MB -> {:.0} MB over {} min (possible leak)",
                    from,
                    to,
                    settings.leak_window_minutes()
                );
                loggable.push(text.clone());
                shown.push(text);
                kinds |= KIND_LEAK;
            }
        }

        self.current = (!shown.is_empty()).then(|| shown.join("; "));
        if kinds == 0 {
            self.logged_kinds = 0;
            self.logged_at = None;
            return None;
        }
        let new_kind = kinds & !self.logged_kinds != 0;
        let due = new_kind || self.logged_at.is_none_or(|t| now.duration_since(t) >= ALERT_LOG_INTERVAL);
        if !due {
            // A kind that went away must count as new if it comes back.
            self.logged_kinds &= kinds;
            return None;
        }
        self.logged_kinds = kinds;
        self.logged_at = Some(now);
        Some(loggable.join("; "))
    }

    /// Forgets the alert (new instance or instance gone); the leak history resets by instance id.
    pub fn clear(&mut self) {
        self.current = None;
        self.logged_at = None;
        self.logged_kinds = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RAM_MB: f64 = 16_000.0;

    fn settings() -> AlertSettings {
        AlertSettings::new(25.0, 60)
    }

    #[test]
    fn window_is_a_multiple_of_four_samples() {
        assert_eq!(AlertSettings::new(25.0, 60).leak_samples, 12);
        assert_eq!(AlertSettings::new(25.0, 7).leak_samples, 4, "too short a window still compares quarters");
        assert_eq!(AlertSettings::new(25.0, 0).leak_samples, 0);
        assert_eq!(AlertSettings::new(25.0, 50).leak_samples, 8);
    }

    #[test]
    fn steady_growth_is_detected() {
        let rising: Vec<f64> = (0..12).map(|i| 400.0 + i as f64 * 20.0).collect();
        let (from, to) = steady_growth(&rising).unwrap();
        assert!(to - from > 150.0);
    }

    #[test]
    fn garbage_collector_sawtooth_is_not_a_leak() {
        let sawtooth = [400.0, 600.0, 420.0, 610.0, 410.0, 590.0, 405.0, 600.0, 415.0, 605.0, 400.0, 595.0];
        assert_eq!(steady_growth(&sawtooth), None);
    }

    #[test]
    fn small_growth_is_not_a_leak() {
        let slow: Vec<f64> = (0..12).map(|i| 1000.0 + i as f64 * 2.0).collect();
        assert_eq!(steady_growth(&slow), None, "22 MB on 1 GB is below both thresholds");
    }

    #[test]
    fn growth_that_levels_off_is_not_a_leak() {
        let plateau = [300.0, 320.0, 340.0, 360.0, 380.0, 400.0, 400.0, 400.0, 400.0, 399.0, 400.0, 398.0];
        assert_eq!(steady_growth(&plateau), None, "last quarter is not above the third");
    }

    #[test]
    fn trend_samples_every_interval_and_resets_for_a_new_instance() {
        let mut trend = MemoryTrend::default();
        let start = Instant::now();
        trend.record(1, 100.0, start, 4, Duration::ZERO);
        trend.record(1, 999.0, start + Duration::from_secs(5), 4, Duration::ZERO); // not due yet
        assert_eq!(trend.samples.len(), 1);
        for i in 1..6 {
            trend.record(1, 100.0 + i as f64, start + LEAK_SAMPLE_INTERVAL * i, 4, Duration::ZERO);
        }
        assert_eq!(trend.samples.len(), 4, "window is capped");
        trend.record(2, 50.0, start + LEAK_SAMPLE_INTERVAL * 6, 4, Duration::ZERO);
        assert_eq!(trend.samples.iter().copied().collect::<Vec<_>>(), vec![50.0]);
    }

    #[test]
    fn trend_ignores_the_warm_up() {
        let mut trend = MemoryTrend::default();
        let start = Instant::now();
        let warmup = LEAK_SAMPLE_INTERVAL * 4;
        for i in 0..4 {
            trend.record(1, 100.0 + i as f64, start + LEAK_SAMPLE_INTERVAL * i, 4, warmup);
        }
        assert!(trend.samples.is_empty(), "samples during warm-up are not kept");
        trend.record(1, 200.0, start + warmup, 4, warmup);
        assert_eq!(trend.samples.len(), 1);
    }

    #[test]
    fn growth_during_warm_up_is_not_a_leak() {
        let quick = AlertSettings::new(0.0, 20); // 4 samples, 20 min warm-up
        let start = Instant::now();
        let mut alerts = MemoryAlerts::default();
        // Fast growth for the first window, then flat.
        for i in 0..8u32 {
            let memory_mb = if i < 4 { 300.0 + 200.0 * f64::from(i) } else { 900.0 };
            let logged = alerts.update(&quick, Sample { instance_id: 3, memory_mb, total_ram_mb: RAM_MB, now: start + LEAK_SAMPLE_INTERVAL * i }, None, 0.8);
            assert_eq!(logged, None, "sample {}", i);
        }
    }

    #[test]
    fn a_new_alert_kind_is_logged_at_once() {
        let quick = AlertSettings::new(25.0, 20);
        let start = Instant::now();
        let mut alerts = MemoryAlerts::default();
        let mut leak_logged = false;
        let mut previous_log: Option<u32> = None;
        // Above 25% of RAM the whole time (logged every 30 min), then steady growth appears after the warm-up.
        for i in 0..9u32 {
            let memory_mb = 5_000.0 + if i >= 4 { 200.0 * f64::from(i) } else { 0.0 };
            let logged = alerts.update(&quick, Sample { instance_id: 9, memory_mb, total_ram_mb: RAM_MB, now: start + LEAK_SAMPLE_INTERVAL * i }, None, 0.8);
            if i == 0 {
                assert!(logged.as_deref().unwrap().contains("High memory"));
            }
            if logged.as_deref().is_some_and(|l| l.contains("possible leak")) && !leak_logged {
                leak_logged = true;
                let since_previous = LEAK_SAMPLE_INTERVAL * (i - previous_log.unwrap());
                assert!(since_previous < ALERT_LOG_INTERVAL, "not held back by the rate limit of the earlier alert");
            }
            if logged.is_some() {
                previous_log = Some(i);
            }
        }
        assert!(leak_logged);
    }

    #[test]
    fn default_warning_applies_only_without_a_limit() {
        let now = Instant::now();
        let mut alerts = MemoryAlerts::default();
        let logged = alerts.update(&settings(), Sample { instance_id: 1, memory_mb: 5_000.0, total_ram_mb: RAM_MB, now }, None, 0.8);
        assert!(logged.unwrap().contains("31% of 16000 MB RAM"));
        assert!(alerts.current.is_some());

        let mut limited = MemoryAlerts::default();
        let logged = limited.update(&settings(), Sample { instance_id: 1, memory_mb: 5_000.0, total_ram_mb: RAM_MB, now }, Some(8_000.0), 0.8);
        assert_eq!(logged, None, "projects with a limit are warned by the guardian itself");
        assert_eq!(limited.current, None, "below that project's own warning threshold");

        let logged = limited.update(&settings(), Sample { instance_id: 1, memory_mb: 7_000.0, total_ram_mb: RAM_MB, now }, Some(8_000.0), 0.8);
        assert_eq!(logged, None);
        assert!(limited.current.unwrap().contains("of 8000 MB limit"), "but it is still shown");
    }

    #[test]
    fn alert_is_logged_once_then_rate_limited_and_cleared() {
        let now = Instant::now();
        let mut alerts = MemoryAlerts::default();
        assert!(alerts.update(&settings(), Sample { instance_id: 1, memory_mb: 5_000.0, total_ram_mb: RAM_MB, now }, None, 0.8).is_some());
        let later = now + Duration::from_secs(60);
        assert_eq!(alerts.update(&settings(), Sample { instance_id: 1, memory_mb: 5_000.0, total_ram_mb: RAM_MB, now: later }, None, 0.8), None, "rate-limited");
        assert!(alerts.current.is_some(), "still shown while rate-limited");

        assert_eq!(alerts.update(&settings(), Sample { instance_id: 1, memory_mb: 1_000.0, total_ram_mb: RAM_MB, now: later }, None, 0.8), None);
        assert_eq!(alerts.current, None, "cleared once memory is back below the threshold");
        assert!(alerts.update(&settings(), Sample { instance_id: 1, memory_mb: 5_000.0, total_ram_mb: RAM_MB, now: later }, None, 0.8).is_some(), "a new episode logs again");
    }

    #[test]
    fn leak_is_reported_after_a_full_window_of_growth() {
        let quick = AlertSettings::new(0.0, 20); // 4 samples, 20 min warm-up, default warning off
        let start = Instant::now();
        let mut alerts = MemoryAlerts::default();
        let mut logged = None;
        for i in 0..8u32 {
            logged = alerts.update(&quick, Sample { instance_id: 7, memory_mb: 300.0 + 100.0 * f64::from(i), total_ram_mb: RAM_MB, now: start + LEAK_SAMPLE_INTERVAL * i }, None, 0.8);
            if i < 7 {
                assert_eq!(logged, None, "no verdict before a full window after the warm-up (sample {})", i);
            }
        }
        assert!(logged.unwrap().contains("possible leak"));
    }
}
