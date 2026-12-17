//! Network throughput sampling from the kernel interface counters.
//!
//! Reads `/proc/net/dev` and interface indices on a blocking worker pool every
//! configured interval and keeps a baseline of the previous counters.
//! Interfaces may be missing, working with zero traffic, reset, or replaced by
//! a new interface with the same name; those states stay distinct.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use crate::model::SpeedConfig;

pub const MAX_INTERFACES: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpeedSettings {
    pub interval: Duration,
    pub interfaces: Vec<String>,
}

impl SpeedSettings {
    pub fn from_config(config: &SpeedConfig) -> Self {
        let seconds = config.interval_seconds.clamp(1, 3600);
        let mut seen = HashSet::new();
        let interfaces = config
            .interfaces
            .iter()
            .filter(|name| {
                !name.is_empty()
                    && name.len() <= 64
                    && !name.contains('/')
                    && *name != "."
                    && *name != ".."
            })
            .filter(|name| seen.insert((*name).clone()))
            .take(MAX_INTERFACES)
            .cloned()
            .collect();
        Self {
            interval: Duration::from_secs(seconds),
            interfaces,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct CounterSample {
    pub ifindex: u32,
    pub rx: u64,
    pub tx: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct InterfaceRate {
    pub name: String,
    pub down: f64,
    pub up: f64,
    pub present: bool,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct SpeedRates {
    pub interfaces: Vec<InterfaceRate>,
}

/// Parse the wanted interfaces out of `/proc/net/dev` text.
pub fn parse_counters(proc_net_dev: &str, wanted: &[String]) -> HashMap<String, (u64, u64)> {
    let mut out = HashMap::new();
    for line in proc_net_dev.lines().skip(2) {
        let Some((name, data)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim();
        if !wanted.iter().any(|w| w == name) {
            continue;
        }
        let mut fields = data.split_whitespace();
        let Some(rx) = fields.next().and_then(|v| v.parse::<u64>().ok()) else {
            continue;
        };
        // Transmit bytes are field index 8 of the interface data.
        let Some(tx) = fields.nth(7).and_then(|v| v.parse::<u64>().ok()) else {
            continue;
        };
        out.insert(name.to_string(), (rx, tx));
    }
    out
}

fn read_ifindex(name: &str) -> u32 {
    std::fs::read_to_string(format!("/sys/class/net/{name}/ifindex"))
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0)
}

/// Read the kernel counters and interface indices off the async workers.
pub async fn read_counters(interfaces: Vec<String>) -> HashMap<String, CounterSample> {
    tokio::task::spawn_blocking(move || {
        let Ok(text) = std::fs::read_to_string("/proc/net/dev") else {
            return HashMap::new();
        };
        parse_counters(&text, &interfaces)
            .into_iter()
            .map(|(name, (rx, tx))| {
                let ifindex = read_ifindex(&name);
                (name, CounterSample { ifindex, rx, tx })
            })
            .collect()
    })
    .await
    .unwrap_or_default()
}

type Baseline = (Instant, HashMap<String, CounterSample>);

pub struct SpeedTracker {
    settings: SpeedSettings,
    previous: Option<Baseline>,
    rates: SpeedRates,
}

impl SpeedTracker {
    fn empty_rates(settings: &SpeedSettings) -> SpeedRates {
        SpeedRates {
            interfaces: settings
                .interfaces
                .iter()
                .map(|name| InterfaceRate {
                    name: name.clone(),
                    down: 0.0,
                    up: 0.0,
                    present: false,
                })
                .collect(),
        }
    }

    pub fn new(settings: SpeedSettings) -> Self {
        let rates = Self::empty_rates(&settings);
        Self {
            settings,
            previous: None,
            rates,
        }
    }

    pub fn settings(&self) -> &SpeedSettings {
        &self.settings
    }

    /// Apply new settings. Returns true when the sampling configuration changed,
    /// in which case the baseline has been cleared.
    pub fn set_settings(&mut self, settings: SpeedSettings) -> bool {
        if self.settings == settings {
            return false;
        }
        self.settings = settings;
        self.previous = None;
        self.rates = Self::empty_rates(&self.settings);
        true
    }

    /// Forget the baseline after resume without discarding the last display.
    pub fn reset(&mut self) {
        self.previous = None;
        for rate in &mut self.rates.interfaces {
            rate.down = 0.0;
            rate.up = 0.0;
        }
    }

    pub fn rates(&self) -> &SpeedRates {
        &self.rates
    }

    fn max_gap(&self) -> Duration {
        let seconds = self
            .settings
            .interval
            .as_secs()
            .saturating_mul(4)
            .clamp(20, 3600);
        Duration::from_secs(seconds)
    }

    pub fn sample(&mut self, now: Instant, counters: HashMap<String, CounterSample>) {
        let elapsed = self
            .previous
            .as_ref()
            .map(|(at, _)| now.saturating_duration_since(*at));
        let reset = match elapsed {
            None => true,
            Some(d) if d.is_zero() || d > self.max_gap() => true,
            Some(_) => false,
        };
        let elapsed_seconds = elapsed.map(|d| d.as_secs_f64()).unwrap_or(0.0);
        let previous_map = self.previous.as_ref().map(|(_, map)| map);
        let mut interfaces = Vec::with_capacity(self.settings.interfaces.len());
        for name in &self.settings.interfaces {
            match counters.get(name) {
                None => interfaces.push(InterfaceRate {
                    name: name.clone(),
                    down: 0.0,
                    up: 0.0,
                    present: false,
                }),
                Some(current) => {
                    let (down, up) = if reset || elapsed_seconds <= 0.0 {
                        (0.0, 0.0)
                    } else if let Some(previous) = previous_map.and_then(|map| map.get(name)) {
                        // A same-name interface replacement changes the index. If
                        // either direction reset, discard both rates for this sample.
                        let replaced = previous.ifindex != current.ifindex;
                        let counter_reset = current.rx < previous.rx || current.tx < previous.tx;
                        if replaced || counter_reset {
                            (0.0, 0.0)
                        } else {
                            (
                                (current.rx - previous.rx) as f64 / elapsed_seconds,
                                (current.tx - previous.tx) as f64 / elapsed_seconds,
                            )
                        }
                    } else {
                        // Interface appeared or reappeared: start a fresh baseline.
                        (0.0, 0.0)
                    };
                    interfaces.push(InterfaceRate {
                        name: name.clone(),
                        down,
                        up,
                        present: true,
                    });
                }
            }
        }
        self.previous = Some((now, counters));
        self.rates = SpeedRates { interfaces };
    }
}

/// Format a rate as at most three digits and a unit, followed by an arrow.
pub fn format_speed(bytes_per_second: f64, arrow: char) -> String {
    let mut number = bytes_per_second.max(0.0) / 1024.0;
    if number < 1000.0 {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let whole = number as u64;
        return format!("{whole}K{arrow}");
    }
    for unit in ['M', 'G'] {
        number /= 1024.0;
        if number < 999.5 || unit == 'G' {
            let text = if number < 9.95 {
                format!("{number:.1}")
            } else {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let whole = (number.round_ties_even() as u64).min(999);
                whole.to_string()
            };
            return format!("{text}{unit}{arrow}");
        }
    }
    unreachable!("the G branch always returns")
}

#[cfg(test)]
mod tests {
    use super::*;

    const K: f64 = 1024.0;
    const M: f64 = K * K;
    const G: f64 = M * K;

    fn settings(interfaces: &[&str]) -> SpeedSettings {
        SpeedSettings {
            interval: Duration::from_secs(5),
            interfaces: interfaces.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn sample(ifindex: u32, rx: u64, tx: u64) -> CounterSample {
        CounterSample { ifindex, rx, tx }
    }

    #[test]
    fn formats_speeds_in_at_most_three_digits() {
        let cases = [
            (-50.0, "0K▾"),
            (0.0, "0K▾"),
            (1023.0, "0K▾"),
            (K, "1K▾"),
            (999.99 * K, "999K▾"),
            (1000.0 * K, "1.0M▾"),
            (1.04 * M, "1.0M▾"),
            (9.94 * M, "9.9M▾"),
            (9.949 * M, "9.9M▾"),
            (9.95 * M, "10M▾"),
            (10.5 * M, "10M▾"),
            (11.5 * M, "12M▾"),
            (12.5 * M, "12M▾"),
            (999.4 * M, "999M▾"),
            (999.5 * M, "1.0G▾"),
            (1023.0 * M, "1.0G▾"),
            (1.5 * G, "1.5G▾"),
            (9.97 * G, "10G▾"),
            (12.5 * G, "12G▾"),
            (2000.0 * G, "999G▾"),
        ];
        for (input, expected) in cases {
            assert_eq!(format_speed(input, '▾'), expected, "input {input}");
        }
    }

    #[test]
    fn parses_proc_net_dev() {
        let text = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo:    1000      10    0    0    0     0          0         0     1000      10    0    0    0     0       0          0
  ppp0:  123456     100    0    0    0     0          0         0     7890      50    0    0    0     0       0          0
  tun0:       5       1    0    0    0     0          0         0        6       1    0    0    0     0       0          0
";
        let wanted = vec!["ppp0".to_string(), "wlan0".to_string()];
        let parsed = parse_counters(text, &wanted);
        assert_eq!(parsed.get("ppp0"), Some(&(123_456, 7890)));
        assert!(!parsed.contains_key("wlan0"));
        assert!(!parsed.contains_key("tun0"));
    }

    #[test]
    fn samples_rates_and_distinguishes_missing_interfaces() {
        let mut tracker = SpeedTracker::new(settings(&["wlan0", "ppp0"]));
        let t0 = Instant::now();
        tracker.sample(
            t0,
            HashMap::from([
                ("wlan0".to_string(), sample(3, 10_000, 5_000)),
                ("ppp0".to_string(), sample(4, 1_000, 1_000)),
            ]),
        );
        // Baseline sample has no rate yet, but presence is known.
        assert!(tracker.rates().interfaces[0].present);
        assert_eq!(tracker.rates().interfaces[0].down, 0.0);

        let t1 = t0 + Duration::from_secs(5);
        tracker.sample(
            t1,
            HashMap::from([
                (
                    "wlan0".to_string(),
                    sample(3, 10_000 + 5 * 2048, 5_000 + 5 * 1024),
                ),
                ("ppp0".to_string(), sample(4, 1_000, 1_000)),
            ]),
        );
        let rates = tracker.rates();
        assert_eq!(rates.interfaces[0].down, 2048.0);
        assert_eq!(rates.interfaces[0].up, 1024.0);
        // Present interface carrying zero bytes stays distinct from a missing one.
        assert!(rates.interfaces[1].present);
        assert_eq!(rates.interfaces[1].down, 0.0);

        let t2 = t1 + Duration::from_secs(5);
        tracker.sample(
            t2,
            HashMap::from([(
                "wlan0".to_string(),
                sample(3, 10_000 + 5 * 2048, 5_000 + 5 * 1024),
            )]),
        );
        let rates = tracker.rates();
        assert!(rates.interfaces[0].present);
        assert!(!rates.interfaces[1].present);
    }

    #[test]
    fn either_counter_reset_clears_both_directions() {
        let mut tracker = SpeedTracker::new(settings(&["wlan0"]));
        let t0 = Instant::now();
        tracker.sample(
            t0,
            HashMap::from([("wlan0".to_string(), sample(3, 100_000, 50_000))]),
        );
        let t1 = t0 + Duration::from_secs(5);
        // RX reset but TX increased: both directions must read zero this sample.
        tracker.sample(
            t1,
            HashMap::from([("wlan0".to_string(), sample(3, 100, 60_000))]),
        );
        assert_eq!(tracker.rates().interfaces[0].down, 0.0);
        assert_eq!(tracker.rates().interfaces[0].up, 0.0);

        let t2 = t1 + Duration::from_secs(5);
        tracker.sample(
            t2,
            HashMap::from([(
                "wlan0".to_string(),
                sample(3, 100 + 5 * 4096, 60_000 + 5 * 1024),
            )]),
        );
        assert_eq!(tracker.rates().interfaces[0].down, 4096.0);
        assert_eq!(tracker.rates().interfaces[0].up, 1024.0);

        // TX reset but RX increased: both directions again read zero.
        let t3 = t2 + Duration::from_secs(5);
        tracker.sample(
            t3,
            HashMap::from([(
                "wlan0".to_string(),
                sample(3, 100 + 5 * 4096 + 9_000_000, 10),
            )]),
        );
        assert_eq!(tracker.rates().interfaces[0].down, 0.0);
        assert_eq!(tracker.rates().interfaces[0].up, 0.0);
    }

    #[test]
    fn same_name_interface_replacement_resets_both_directions() {
        let mut tracker = SpeedTracker::new(settings(&["wwp0s20f0u5u3i1"]));
        let t0 = Instant::now();
        tracker.sample(
            t0,
            HashMap::from([("wwp0s20f0u5u3i1".to_string(), sample(12, 1_000, 2_000))]),
        );
        // Interface index changed (re-enumerated) and counters moved forward.
        let t1 = t0 + Duration::from_secs(5);
        tracker.sample(
            t1,
            HashMap::from([(
                "wwp0s20f0u5u3i1".to_string(),
                sample(19, 1_000_000, 2_000_000),
            )]),
        );
        assert_eq!(tracker.rates().interfaces[0].down, 0.0);
        assert_eq!(tracker.rates().interfaces[0].up, 0.0);

        // The new interface becomes the baseline on the following sample.
        let t2 = t1 + Duration::from_secs(5);
        tracker.sample(
            t2,
            HashMap::from([(
                "wwp0s20f0u5u3i1".to_string(),
                sample(19, 1_000_000 + 5 * 2048, 2_000_000 + 5 * 1024),
            )]),
        );
        assert_eq!(tracker.rates().interfaces[0].down, 2048.0);
        assert_eq!(tracker.rates().interfaces[0].up, 1024.0);
    }

    #[test]
    fn long_gap_resets_baseline_instead_of_averaging() {
        let mut tracker = SpeedTracker::new(settings(&["wlan0"]));
        let t0 = Instant::now();
        tracker.sample(
            t0,
            HashMap::from([("wlan0".to_string(), sample(3, 100_000, 50_000))]),
        );
        let t1 = t0 + Duration::from_secs(5);
        tracker.sample(
            t1,
            HashMap::from([(
                "wlan0".to_string(),
                sample(3, 100_000 + 5 * 2048, 50_000 + 5 * 1024),
            )]),
        );
        assert_eq!(tracker.rates().interfaces[0].down, 2048.0);

        let t2 = t1 + Duration::from_secs(300);
        tracker.sample(
            t2,
            HashMap::from([(
                "wlan0".to_string(),
                sample(
                    3,
                    100_000 + 5 * 2048 + 9_000_000,
                    50_000 + 5 * 1024 + 9_000_000,
                ),
            )]),
        );
        assert_eq!(tracker.rates().interfaces[0].down, 0.0);
        assert_eq!(tracker.rates().interfaces[0].up, 0.0);
    }

    #[test]
    fn reset_and_settings_change_clear_the_baseline() {
        let mut tracker = SpeedTracker::new(settings(&["wlan0"]));
        let t0 = Instant::now();
        tracker.sample(t0, HashMap::from([("wlan0".to_string(), sample(3, 0, 0))]));
        let t1 = t0 + Duration::from_secs(5);
        tracker.sample(
            t1,
            HashMap::from([("wlan0".to_string(), sample(3, 5 * 2048, 0))]),
        );
        assert_eq!(tracker.rates().interfaces[0].down, 2048.0);

        tracker.reset();
        assert_eq!(tracker.rates().interfaces[0].down, 0.0);
        let t2 = t1 + Duration::from_secs(5);
        tracker.sample(
            t2,
            HashMap::from([("wlan0".to_string(), sample(3, 5 * 2048 + 9_000, 0))]),
        );
        // The first sample after a reset only establishes a fresh baseline.
        assert_eq!(tracker.rates().interfaces[0].down, 0.0);

        let next = settings(&["wlan0", "ppp0"]);
        assert!(tracker.set_settings(next.clone()));
        assert_eq!(tracker.rates().interfaces.len(), 2);
        assert!(tracker.rates().interfaces.iter().all(|rate| !rate.present));
        assert!(!tracker.set_settings(next));
    }

    #[test]
    fn bounds_and_deduplicates_configured_interfaces() {
        let many: Vec<String> = (0..100).map(|i| format!("if{i}")).collect();
        let configured = SpeedConfig {
            interval_seconds: 0,
            interfaces: many,
        };
        let parsed = SpeedSettings::from_config(&configured);
        assert_eq!(parsed.interval, Duration::from_secs(1));
        assert_eq!(parsed.interfaces.len(), MAX_INTERFACES);
        let dup = SpeedConfig {
            interval_seconds: 10_000,
            interfaces: vec![
                "a".into(),
                "a".into(),
                "".into(),
                "../etc".into(),
                "b".into(),
            ],
        };
        let parsed = SpeedSettings::from_config(&dup);
        assert_eq!(parsed.interval, Duration::from_secs(3600));
        assert_eq!(parsed.interfaces, vec!["a".to_string(), "b".to_string()]);
    }
}
