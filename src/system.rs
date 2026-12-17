//! CPU, brightness, battery, power profile, clock and session controls.
//!
//! The service is event driven: D-Bus signals drive battery and power profile
//! updates, the clock wakes on minute boundaries, CPU and brightness use small
//! bounded timers, and detailed CPU data is sampled only while its panel is
//! visible. Backlight writes happen only in response to an explicit command.

use crate::desktop::LogoutCommand;
use crate::model::{
    Action, Command, Config, Context, Icon, Indicator, Item, Panel, Row, Service, Settings, View,
};
use chrono::{DateTime, Local, Timelike};
use futures::{Stream, StreamExt};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::mpsc;
#[cfg(test)]
use tokio::sync::watch;
use tokio::time::{Instant, sleep_until};
use zbus::zvariant::OwnedValue;

const INFINITE_SLEEP: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_BATTERY_SECONDS: i64 = 30 * 24 * 60 * 60;

// ---------------------------------------------------------------------------
// Public entry point
// ---------------------------------------------------------------------------

/// Run the system service until the command channel closes.
pub async fn run(ctx: Context, logout: LogoutCommand) {
    run_engine(ctx, EngineEnv::system(logout)).await;
}

// Compile-time check that the public future is Send.
#[allow(dead_code)]
fn _run_future_is_send(ctx: Context, logout: LogoutCommand) {
    fn check<F: std::future::Future + Send>(_: F) {}
    check(run(ctx, logout));
}

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
struct CpuTimes {
    total: u64,
    idle: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
struct ProcStat {
    aggregate: Option<CpuTimes>,
    core_count: usize,
    cores: Vec<(u32, CpuTimes)>,
}

fn parse_cpu_times_line(line: &str) -> Option<(String, CpuTimes)> {
    let mut fields = line.split_whitespace();
    let label = fields.next()?;
    if !label.starts_with("cpu") {
        return None;
    }
    let mut nums = [0u64; 8];
    let mut count = 0usize;
    for slot in nums.iter_mut() {
        let Some(token) = fields.next() else { break };
        *slot = token.parse::<u64>().ok()?;
        count += 1;
    }
    if count < 4 {
        return None;
    }
    // Fields 8 and 9 (guest, guest_nice) are already included in user/nice.
    let total = nums
        .iter()
        .take(count)
        .fold(0u64, |a, b| a.saturating_add(*b));
    let idle = nums[3].saturating_add(nums[4]);
    Some((label.to_string(), CpuTimes { total, idle }))
}

fn parse_proc_stat(text: &str, include_cores: bool) -> ProcStat {
    let mut out = ProcStat::default();
    for line in text.lines() {
        let Some((label, times)) = parse_cpu_times_line(line) else {
            continue;
        };
        if label == "cpu" {
            if out.aggregate.is_none() {
                out.aggregate = Some(times);
            }
            continue;
        }
        let Some(rest) = label.strip_prefix("cpu") else {
            continue;
        };
        if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        out.core_count = out.core_count.saturating_add(1);
        if include_cores && let Ok(id) = rest.parse::<u32>() {
            out.cores.push((id, times));
        }
    }
    out
}

fn cpu_core_ids_from_stat(text: &str) -> Option<Vec<u32>> {
    let ids: Vec<u32> = parse_proc_stat(text, true)
        .cores
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    (!ids.is_empty()).then_some(ids)
}

fn next_core_usage(
    previous: Option<&[(u32, CpuTimes)]>,
    previous_usage: &[(u32, Option<f64>)],
    cores: &[(u32, CpuTimes)],
) -> Vec<(u32, Option<f64>)> {
    let Some(previous) = previous else {
        return cores.iter().map(|(id, _)| (*id, None)).collect();
    };
    if previous.len() != cores.len()
        || previous
            .iter()
            .zip(cores.iter())
            .any(|((old_id, _), (new_id, _))| old_id != new_id)
        || previous
            .iter()
            .zip(cores.iter())
            .any(|((_, old), (_, new))| new.total < old.total)
    {
        return cores.iter().map(|(id, _)| (*id, None)).collect();
    }
    previous
        .iter()
        .zip(cores.iter())
        .enumerate()
        .map(|(index, ((id, old), (_, new)))| {
            let usage = if new.total > old.total {
                Some(cpu_utilization(*old, *new))
            } else {
                previous_usage
                    .get(index)
                    .filter(|(usage_id, _)| usage_id == id)
                    .and_then(|(_, usage)| *usage)
            };
            (*id, usage)
        })
        .collect()
}

fn cpu_utilization(old: CpuTimes, new: CpuTimes) -> f64 {
    let elapsed = new.total.saturating_sub(old.total);
    if elapsed == 0 {
        return 0.0;
    }
    let idle = new.idle.saturating_sub(old.idle).min(elapsed);
    (elapsed - idle) as f64 / elapsed as f64
}

fn cpu_percent(usage: f64) -> u32 {
    if !usage.is_finite() {
        return 0;
    }
    (usage * 100.0).round().clamp(0.0, 100.0) as u32
}

fn read_loadavg(path: &Path) -> Option<[f64; 3]> {
    let text = fs::read_to_string(path).ok()?;
    let mut it = text.split_whitespace().take(3);
    let a = it.next()?.parse::<f64>().ok()?;
    let b = it.next()?.parse::<f64>().ok()?;
    let c = it.next()?.parse::<f64>().ok()?;
    if [a, b, c].iter().all(|v| v.is_finite()) {
        Some([a, b, c])
    } else {
        None
    }
}

fn read_temperature(hwmon_dir: &Path) -> Option<f64> {
    let mut entries: Vec<_> = fs::read_dir(hwmon_dir).ok()?.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries.into_iter().take(64) {
        let dir = entry.path();
        let Ok(name) = fs::read_to_string(dir.join("name")) else {
            continue;
        };
        if !matches!(name.trim(), "coretemp" | "k10temp" | "zenpower") {
            continue;
        }
        if let Ok(raw) = fs::read_to_string(dir.join("temp1_input"))
            && let Ok(milli) = raw.trim().parse::<i64>()
        {
            let celsius = milli as f64 / 1000.0;
            if celsius.is_finite() {
                return Some(celsius);
            }
        }
    }
    None
}

fn validate_device_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.'))
}

fn percent_from_units(current: u64, max: u64) -> u32 {
    if max == 0 {
        return 0;
    }
    let cur = current.min(max) as u128;
    let max = max as u128;
    ((cur * 100 + max / 2) / max).min(100) as u32
}

fn brightness_units(percent: u32, max: u64) -> u64 {
    if max == 0 {
        return 0;
    }
    let pct = u128::from(percent.min(100));
    let max = max as u128;
    let units = (max * pct + 50) / 100;
    units.clamp(1, max) as u64
}

fn clamp_brightness_value(value: i32) -> u32 {
    value.clamp(1, 100) as u32
}

fn step_brightness(current: u32, delta: i32) -> u32 {
    let next = i64::from(current) + i64::from(delta);
    next.clamp(1, 100) as u32
}

/// Only slider writes (absolute percentage "set" commands) are coalescible.
fn is_absolute_brightness_set(command: &Command) -> bool {
    command.service == Service::System
        && matches!(command.verb.as_str(), "brightness" | "backlight")
        && command.target == "set"
}

/// Replace `command` with the newest already-queued consecutive absolute
/// brightness set command. Stop at the first non-matching command and return
/// it separately so the caller can process it next without reordering. The
/// scan is synchronous and bounded by the queue length at entry.
fn coalesce_queued_brightness(
    mut command: Command,
    receiver: &mut mpsc::Receiver<Command>,
) -> (Command, Option<Command>) {
    if !is_absolute_brightness_set(&command) {
        return (command, None);
    }
    let queued = receiver.len();
    let mut deferred = None;
    for _ in 0..queued {
        match receiver.try_recv() {
            Ok(next) if is_absolute_brightness_set(&next) => command = next,
            Ok(next) => {
                deferred = Some(next);
                break;
            }
            Err(_) => break,
        }
    }
    (command, deferred)
}

fn brightness_target(command: &Command, current: u32) -> Option<u32> {
    match command.target.as_str() {
        "set" | "absolute" => Some(clamp_brightness_value(command.value)),
        "step" | "adjust" => Some(step_brightness(current, command.value)),
        "up" => Some(step_brightness(
            current,
            if command.value > 0 { command.value } else { 20 },
        )),
        "down" => Some(step_brightness(
            current,
            -if command.value > 0 { command.value } else { 20 },
        )),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BatteryStatus {
    Charging,
    Discharging,
    Full,
    NotCharging,
    Empty,
    Unknown,
}

impl BatteryStatus {
    fn from_sysfs(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "charging" => Self::Charging,
            "discharging" => Self::Discharging,
            "full" => Self::Full,
            "not charging" => Self::NotCharging,
            "empty" => Self::Empty,
            _ => Self::Unknown,
        }
    }

    fn from_upower(state: u32) -> Self {
        match state {
            1 => Self::Charging,
            5 => Self::NotCharging,
            2 | 6 => Self::Discharging,
            3 => Self::Empty,
            4 => Self::Full,
            _ => Self::Unknown,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Charging => "Charging",
            Self::Discharging => "Discharging",
            Self::Full => "Full",
            Self::NotCharging => "Not charging",
            Self::Empty => "Empty",
            Self::Unknown => "Unknown",
        }
    }

    fn implies_plugged(self) -> Option<bool> {
        match self {
            Self::Charging | Self::Full | Self::NotCharging => Some(true),
            Self::Discharging | Self::Empty => Some(false),
            Self::Unknown => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct BatteryReading {
    percent: u32,
    status: BatteryStatus,
    plugged: bool,
    seconds: Option<i64>,
}

fn sanitize_seconds(value: i64) -> Option<i64> {
    (value > 0 && value <= MAX_BATTERY_SECONDS).then_some(value)
}

fn parse_upower_battery(
    present: bool,
    dev_type: u32,
    percentage: f64,
    state: u32,
    time_to_empty: i64,
    time_to_full: i64,
) -> Option<BatteryReading> {
    if !present || !(dev_type == 2 || dev_type == 3) || !percentage.is_finite() {
        return None;
    }
    let percent = percentage.round().clamp(0.0, 100.0) as u32;
    let status = BatteryStatus::from_upower(state);
    let plugged = status.implies_plugged().unwrap_or(false);
    let seconds = match status {
        BatteryStatus::Discharging => sanitize_seconds(time_to_empty),
        BatteryStatus::Charging => sanitize_seconds(time_to_full),
        _ => None,
    };
    Some(BatteryReading {
        percent,
        status,
        plugged,
        seconds,
    })
}

fn parse_sysfs_battery(
    capacity: &str,
    status: &str,
    time_to_empty: Option<&str>,
    time_to_full: Option<&str>,
    fallback_seconds: Option<i64>,
    online: bool,
) -> Result<BatteryReading, String> {
    let raw_pct = capacity
        .trim()
        .parse::<f64>()
        .map_err(|_| "Battery capacity unreadable".to_string())?;
    if !raw_pct.is_finite() {
        return Err("Battery capacity unreadable".to_string());
    }
    let percent = raw_pct.round().clamp(0.0, 100.0) as u32;
    let status = BatteryStatus::from_sysfs(status);
    let plugged = status.implies_plugged().unwrap_or(online);
    let parse_time = |value: Option<&str>| {
        value
            .and_then(|s| s.trim().parse::<i64>().ok())
            .and_then(sanitize_seconds)
    };
    let seconds = match status {
        BatteryStatus::Discharging => {
            parse_time(time_to_empty).or_else(|| sanitize_seconds(fallback_seconds.unwrap_or(0)))
        }
        BatteryStatus::Charging => {
            parse_time(time_to_full).or_else(|| sanitize_seconds(fallback_seconds.unwrap_or(0)))
        }
        _ => None,
    };
    Ok(BatteryReading {
        percent,
        status,
        plugged,
        seconds,
    })
}

fn format_remaining(seconds: i64) -> String {
    let minutes = ((seconds.max(0) + 30) / 60).max(1);
    format!("{}:{:02}", minutes / 60, minutes % 60)
}

fn cycle_profile_backwards(available: &[String], active: Option<&str>) -> Option<String> {
    if available.is_empty() {
        return None;
    }
    let index = active
        .and_then(|a| available.iter().position(|p| p == a))
        .unwrap_or(0);
    let next = if active.is_some() {
        (index + available.len() - 1) % available.len()
    } else {
        available.len() - 1
    };
    Some(available[next].clone())
}

fn cycle_profile_forwards(available: &[String], active: Option<&str>) -> Option<String> {
    if available.is_empty() {
        return None;
    }
    let index = active
        .and_then(|a| available.iter().position(|p| p == a))
        .unwrap_or(available.len() - 1);
    let next = (index + 1) % available.len();
    Some(available[next].clone())
}

fn format_clock_time(now: DateTime<Local>) -> String {
    now.format("%-I:%M %p").to_string()
}

fn format_clock_date(now: DateTime<Local>) -> String {
    now.format("%Y-%m-%d").to_string()
}

fn format_clock_tooltip(now: DateTime<Local>) -> String {
    now.format("%A, %e %B %Y").to_string()
}

fn next_clock_delay(second: u32, nanosecond: u32) -> Duration {
    let ms_into_minute =
        u64::from(second.min(59)) * 1000 + u64::from(nanosecond.min(999_999_999)) / 1_000_000;
    let ms = 60_000u64.saturating_sub(ms_into_minute) + 5;
    Duration::from_millis(ms.max(1))
}

fn next_clock_deadline(now: DateTime<Local>) -> Instant {
    Instant::now() + next_clock_delay(now.second(), now.nanosecond())
}

// ---------------------------------------------------------------------------
// Filesystem paths and async readers/writers
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Paths {
    cpu_stat: PathBuf,
    cpu_loadavg: PathBuf,
    hwmon: PathBuf,
    backlight: PathBuf,
    power_supply: PathBuf,
}

impl Paths {
    fn system() -> Self {
        Self {
            cpu_stat: PathBuf::from("/proc/stat"),
            cpu_loadavg: PathBuf::from("/proc/loadavg"),
            hwmon: PathBuf::from("/sys/class/hwmon"),
            backlight: PathBuf::from("/sys/class/backlight"),
            power_supply: PathBuf::from("/sys/class/power_supply"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct BacklightDevice {
    device: String,
    path: PathBuf,
    max: u64,
    percent: u32,
}

fn read_backlight_dir(dir: &Path) -> Option<BacklightDevice> {
    let entries = fs::read_dir(dir).ok()?;
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let device = entry.file_name().to_string_lossy().to_string();
        if !validate_device_name(&device) {
            continue;
        }
        let path = entry.path();
        let Ok(current_raw) = fs::read_to_string(path.join("brightness")) else {
            continue;
        };
        let Ok(max_raw) = fs::read_to_string(path.join("max_brightness")) else {
            continue;
        };
        let Ok(current) = current_raw.trim().parse::<u64>() else {
            continue;
        };
        let Ok(max) = max_raw.trim().parse::<u64>() else {
            continue;
        };
        if max == 0 {
            continue;
        }
        let percent = percent_from_units(current, max);
        return Some(BacklightDevice {
            device,
            path,
            max,
            percent,
        });
    }
    None
}

async fn read_backlight_async(paths: Paths) -> Option<BacklightDevice> {
    let dir = paths.backlight;
    tokio::task::spawn_blocking(move || read_backlight_dir(&dir))
        .await
        .ok()
        .flatten()
}

async fn write_sysfs_brightness(path: PathBuf, units: u64) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        fs::write(path.join("brightness"), units.to_string())
            .map_err(|_| "sysfs backlight write failed".to_string())
    })
    .await
    .map_err(|_| "sysfs backlight write cancelled".to_string())?
}

struct CpuDetailSample {
    stat: Option<ProcStat>,
    temp: Option<f64>,
    loadavg: Option<[f64; 3]>,
}

async fn read_cpu_core_ids_async(path: PathBuf) -> Option<Vec<u32>> {
    tokio::task::spawn_blocking(move || {
        fs::read_to_string(path)
            .ok()
            .and_then(|text| cpu_core_ids_from_stat(&text))
    })
    .await
    .ok()
    .flatten()
}

async fn read_cpu_detail_async(paths: Paths) -> CpuDetailSample {
    tokio::task::spawn_blocking(move || {
        let stat = fs::read_to_string(&paths.cpu_stat)
            .ok()
            .map(|text| parse_proc_stat(&text, true));
        let loadavg = read_loadavg(&paths.cpu_loadavg);
        let temp = read_temperature(&paths.hwmon);
        CpuDetailSample {
            stat,
            temp,
            loadavg,
        }
    })
    .await
    .unwrap_or(CpuDetailSample {
        stat: None,
        temp: None,
        loadavg: None,
    })
}

fn battery_fallback_seconds(bat: &Path, status: BatteryStatus) -> Option<i64> {
    let read_f = |name: &str| {
        fs::read_to_string(bat.join(name))
            .ok()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.0)
    };
    let estimate = |now: Option<f64>, full: Option<f64>, rate: Option<f64>| -> Option<i64> {
        let now = now?;
        let rate = rate?;
        let amount = match status {
            BatteryStatus::Discharging => now,
            BatteryStatus::Charging => (full? - now).max(0.0),
            _ => return None,
        };
        let secs = (amount / rate * 3600.0).round();
        if secs.is_finite() && secs >= 0.0 && secs <= MAX_BATTERY_SECONDS as f64 {
            Some(secs as i64)
        } else {
            None
        }
    };
    estimate(
        read_f("energy_now"),
        read_f("energy_full"),
        read_f("power_now"),
    )
    .or_else(|| {
        estimate(
            read_f("charge_now"),
            read_f("charge_full"),
            read_f("current_now"),
        )
    })
}

fn read_sysfs_battery_blocking(dir: &Path) -> Result<Option<BatteryReading>, String> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return Ok(None),
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    let battery = paths
        .iter()
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("BAT"))
        })
        .cloned();
    let Some(battery) = battery else {
        return Ok(None);
    };
    let online = paths.iter().any(|p| {
        fs::read_to_string(p.join("online"))
            .map(|s| s.trim() == "1")
            .unwrap_or(false)
    });
    let capacity = fs::read_to_string(battery.join("capacity"))
        .map_err(|_| "Battery capacity unreadable".to_string())?;
    let status_text = fs::read_to_string(battery.join("status")).unwrap_or_default();
    let status = BatteryStatus::from_sysfs(&status_text);
    let time_to_empty = fs::read_to_string(battery.join("time_to_empty_now")).ok();
    let time_to_full = fs::read_to_string(battery.join("time_to_full_now")).ok();
    let fallback = battery_fallback_seconds(&battery, status);
    let reading = parse_sysfs_battery(
        &capacity,
        &status_text,
        time_to_empty.as_deref(),
        time_to_full.as_deref(),
        fallback,
        online,
    )?;
    Ok(Some(reading))
}

async fn read_sysfs_battery_async(paths: Paths) -> Result<Option<BatteryReading>, String> {
    let dir = paths.power_supply;
    tokio::task::spawn_blocking(move || read_sysfs_battery_blocking(&dir))
        .await
        .map_err(|_| "Battery read cancelled".to_string())?
}

// ---------------------------------------------------------------------------
// System D-Bus integration
// ---------------------------------------------------------------------------

const DBUS_PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const UPOWER_DEST: &str = "org.freedesktop.UPower";
const UPOWER_DISPLAY_PATH: &str = "/org/freedesktop/UPower/devices/DisplayDevice";
const UPOWER_DEVICE_IFACE: &str = "org.freedesktop.UPower.Device";

const PROFILE_CANDIDATES: [(&str, &str, &str); 2] = [
    (
        "org.freedesktop.UPower.PowerProfiles",
        "/org/freedesktop/UPower/PowerProfiles",
        "org.freedesktop.UPower.PowerProfiles",
    ),
    (
        "net.hadess.PowerProfiles",
        "/net/hadess/PowerProfiles",
        "net.hadess.PowerProfiles",
    ),
];

#[derive(Clone)]
struct BusHandle {
    conn: Arc<tokio::sync::RwLock<Option<zbus::Connection>>>,
}

impl BusHandle {
    fn new() -> Self {
        Self {
            conn: Arc::new(tokio::sync::RwLock::new(None)),
        }
    }

    async fn get(&self) -> Option<zbus::Connection> {
        let guard = self.conn.read().await;
        match guard.as_ref() {
            Some(conn) if !conn.is_closed() => Some(conn.clone()),
            _ => None,
        }
    }

    async fn set(&self, conn: Option<zbus::Connection>) {
        *self.conn.write().await = conn;
    }
}

/// Aborts a spawned background task when the owning engine future is dropped.
struct AbortOnDrop(Option<tokio::task::JoinHandle<()>>);

impl AbortOnDrop {
    fn new(handle: tokio::task::JoinHandle<()>) -> Self {
        Self(Some(handle))
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

async fn dbus_get_property(
    conn: &zbus::Connection,
    dest: &str,
    path: &str,
    interface: &str,
    property: &str,
) -> Result<OwnedValue, String> {
    let body = (interface, property);
    let future = conn.call_method(Some(dest), path, Some(DBUS_PROPERTIES), "Get", &body);
    let reply = tokio::time::timeout(Duration::from_millis(800), future)
        .await
        .map_err(|_| "D-Bus property read timed out".to_string())?
        .map_err(|e| e.to_string())?;
    reply
        .body()
        .deserialize::<OwnedValue>()
        .map_err(|e| e.to_string())
}

async fn dbus_get_all_properties(
    conn: &zbus::Connection,
    dest: &str,
    path: &str,
    interface: &str,
) -> Result<HashMap<String, OwnedValue>, String> {
    let body = (interface,);
    let future = conn.call_method(Some(dest), path, Some(DBUS_PROPERTIES), "GetAll", &body);
    let reply = tokio::time::timeout(Duration::from_millis(800), future)
        .await
        .map_err(|_| "D-Bus property read timed out".to_string())?
        .map_err(|e| e.to_string())?;
    reply
        .body()
        .deserialize::<HashMap<String, OwnedValue>>()
        .map_err(|e| e.to_string())
}

async fn dbus_set_string_property(
    conn: &zbus::Connection,
    dest: &str,
    path: &str,
    interface: &str,
    property: &str,
    value: &str,
) -> Result<(), String> {
    let body = (
        interface,
        property,
        zbus::zvariant::Value::new(value.to_string()),
    );
    let future = conn.call_method(Some(dest), path, Some(DBUS_PROPERTIES), "Set", &body);
    let reply = tokio::time::timeout(Duration::from_millis(1500), future)
        .await
        .map_err(|_| "D-Bus property write timed out".to_string())?
        .map_err(|e| e.to_string())?;
    let _ = reply;
    Ok(())
}

fn value_as_f64(value: &OwnedValue) -> Option<f64> {
    if let Ok(v) = f64::try_from(value.clone()) {
        return Some(v);
    }
    if let Ok(v) = u32::try_from(value.clone()) {
        return Some(f64::from(v));
    }
    if let Ok(v) = i32::try_from(value.clone()) {
        return Some(f64::from(v));
    }
    if let Ok(v) = u64::try_from(value.clone()) {
        return Some(v as f64);
    }
    if let Ok(v) = i64::try_from(value.clone()) {
        return Some(v as f64);
    }
    None
}

fn value_as_i64(value: &OwnedValue) -> Option<i64> {
    if let Ok(v) = i64::try_from(value.clone()) {
        return Some(v);
    }
    if let Ok(v) = u64::try_from(value.clone()) {
        return i64::try_from(v).ok();
    }
    if let Ok(v) = i32::try_from(value.clone()) {
        return Some(i64::from(v));
    }
    if let Ok(v) = u32::try_from(value.clone()) {
        return Some(i64::from(v));
    }
    if let Ok(v) = f64::try_from(value.clone()) {
        return Some(v.round() as i64);
    }
    None
}

async fn read_upower_battery(conn: &zbus::Connection) -> Option<BatteryReading> {
    let map = dbus_get_all_properties(conn, UPOWER_DEST, UPOWER_DISPLAY_PATH, UPOWER_DEVICE_IFACE)
        .await
        .ok()?;
    let present = map
        .get("IsPresent")
        .and_then(|v| bool::try_from(v.clone()).ok())
        .unwrap_or(false);
    let dev_type = map
        .get("Type")
        .and_then(|v| u32::try_from(v.clone()).ok())
        .unwrap_or(0);
    let percentage = map.get("Percentage").and_then(value_as_f64)?;
    let state = map
        .get("State")
        .and_then(|v| u32::try_from(v.clone()).ok())
        .unwrap_or(0);
    let time_to_empty = map.get("TimeToEmpty").and_then(value_as_i64).unwrap_or(0);
    let time_to_full = map.get("TimeToFull").and_then(value_as_i64).unwrap_or(0);
    parse_upower_battery(
        present,
        dev_type,
        percentage,
        state,
        time_to_empty,
        time_to_full,
    )
}

async fn read_profiles_dbus(conn: &zbus::Connection) -> Result<(ProfileState, usize), String> {
    let mut last_error = "No power profiles service".to_string();
    for (index, (dest, path, interface)) in PROFILE_CANDIDATES.iter().enumerate() {
        let profiles = match dbus_get_property(conn, dest, path, interface, "Profiles").await {
            Ok(value) => value,
            Err(error) => {
                last_error = error;
                continue;
            }
        };
        let active = match dbus_get_property(conn, dest, path, interface, "ActiveProfile").await {
            Ok(value) => value,
            Err(error) => {
                last_error = error;
                continue;
            }
        };
        let profiles: Vec<HashMap<String, OwnedValue>> = match profiles.try_into() {
            Ok(profiles) => profiles,
            Err(error) => {
                last_error = error.to_string();
                continue;
            }
        };
        let available: Vec<String> = profiles
            .into_iter()
            .filter_map(|mut item| {
                item.remove("Profile")
                    .and_then(|value| String::try_from(value).ok())
            })
            .fold(Vec::new(), |mut list, profile| {
                if list.len() < 32 && !list.contains(&profile) {
                    list.push(profile);
                }
                list
            });
        let active = String::try_from(active).ok();
        if available.is_empty() && active.is_none() {
            last_error = "No power profiles".to_string();
            continue;
        }
        return Ok((ProfileState { available, active }, index));
    }
    Err(last_error)
}

async fn set_profile_dbus(
    conn: &zbus::Connection,
    service_index: usize,
    profile: &str,
) -> Result<(), String> {
    let (dest, path, interface) = PROFILE_CANDIDATES
        .get(service_index)
        .ok_or_else(|| "No power profiles service".to_string())?;
    dbus_set_string_property(conn, dest, path, interface, "ActiveProfile", profile).await
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BusEvent {
    Battery,
    Profiles,
    Resync,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Subscriptions {
    battery: bool,
    profiles: bool,
}

impl Subscriptions {
    fn is_empty(self) -> bool {
        !self.battery && !self.profiles
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Demand {
    /// True only while the power panel is visible; it is the sole consumer of
    /// CPU data (both aggregate and per-core).
    cpu: bool,
    brightness: bool,
    battery: bool,
    profile: bool,
    clock: bool,
}

impl Demand {
    fn from_settings(settings: &Settings) -> Self {
        let right = &settings.config.bar.right;
        let has = |name: &str| right.iter().any(|module| module == name);
        let panel = settings.panel.as_deref();
        let power_panel = panel == Some("power");
        let main_panel = panel == Some("main");
        Self {
            cpu: power_panel,
            brightness: has("brightness") || panel == Some("brightness") || main_panel,
            battery: has("power") || power_panel || main_panel,
            profile: has("power") || power_panel || main_panel,
            clock: has("clock"),
        }
    }

    fn subscriptions(self) -> Subscriptions {
        Subscriptions {
            battery: self.battery,
            profiles: self.profile,
        }
    }

    fn periodic_battery(self) -> bool {
        self.battery || self.profile
    }

    /// Power module, dashboard or power panel visibility: enough reason for
    /// the one-shot initial CPU core-ID read.
    fn needs_cpu_ids(self) -> bool {
        self.cpu || self.battery || self.profile
    }
}

fn make_signal_rule(
    interface: &'static str,
    member: &'static str,
    path: &'static str,
) -> Option<zbus::MatchRule<'static>> {
    let builder = zbus::MatchRule::builder().msg_type(zbus::message::Type::Signal);
    let builder = builder.interface(interface).ok()?;
    let builder = builder.member(member).ok()?;
    let builder = builder.path(path).ok()?;
    Some(builder.build())
}

type BusStream = Pin<Box<dyn Stream<Item = Result<Option<BusEvent>, ()>> + Send>>;

fn boxed_signal_stream(
    messages: zbus::MessageStream,
    map: impl Fn(zbus::Message) -> Option<BusEvent> + Send + 'static,
) -> BusStream {
    Box::pin(messages.map(move |message| match message {
        Ok(message) => Ok(map(message)),
        Err(_) => Err(()),
    }))
}

async fn run_bus_task(bus: BusHandle, events: mpsc::Sender<BusEvent>, subs: Subscriptions) {
    let mut backoff = Duration::from_millis(500);
    loop {
        if events.is_closed() {
            break;
        }
        let connected =
            tokio::time::timeout(Duration::from_secs(3), zbus::Connection::system()).await;
        let Ok(Ok(conn)) = connected else {
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(30));
            continue;
        };

        let streams = build_signal_streams(&conn, subs).await;
        let Ok(streams) = streams else {
            let _ = bus.set(None).await;
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(30));
            continue;
        };

        bus.set(Some(conn)).await;
        backoff = Duration::from_millis(500);
        if events.send(BusEvent::Resync).await.is_err() {
            bus.set(None).await;
            break;
        }

        let mut combined = futures::stream::select_all(streams);
        while let Some(item) = combined.next().await {
            match item {
                Ok(Some(event)) => {
                    if events.send(event).await.is_err() {
                        break;
                    }
                }
                Ok(None) => {}
                Err(()) => break,
            }
        }
        bus.set(None).await;
        tokio::time::sleep(backoff).await;
        backoff = Duration::from_millis(500);
    }
}

async fn build_signal_streams(
    conn: &zbus::Connection,
    subs: Subscriptions,
) -> Result<Vec<BusStream>, String> {
    let mut streams: Vec<BusStream> = Vec::new();

    if subs.battery {
        let battery_rule =
            make_signal_rule(DBUS_PROPERTIES, "PropertiesChanged", UPOWER_DISPLAY_PATH)
                .ok_or_else(|| "invalid match rule".to_string())?;
        let battery_stream = zbus::MessageStream::for_match_rule(battery_rule, conn, Some(16))
            .await
            .map_err(|e| e.to_string())?;
        streams.push(boxed_signal_stream(battery_stream, |_| {
            Some(BusEvent::Battery)
        }));
    }

    if subs.profiles {
        for (_, path, _) in PROFILE_CANDIDATES.iter() {
            let rule = zbus::MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .interface(DBUS_PROPERTIES)
                .map_err(|e| e.to_string())?
                .member("PropertiesChanged")
                .map_err(|e| e.to_string())?
                .path(*path)
                .map_err(|e| e.to_string())?
                .build();
            let stream = zbus::MessageStream::for_match_rule(rule, conn, Some(16))
                .await
                .map_err(|e| e.to_string())?;
            streams.push(boxed_signal_stream(stream, |_| Some(BusEvent::Profiles)));
        }
    }

    if subs.battery || subs.profiles {
        let owner_rule = make_signal_rule(
            "org.freedesktop.DBus",
            "NameOwnerChanged",
            "/org/freedesktop/DBus",
        )
        .ok_or_else(|| "invalid match rule".to_string())?;
        let owner_stream = zbus::MessageStream::for_match_rule(owner_rule, conn, Some(64))
            .await
            .map_err(|e| e.to_string())?;
        streams.push(boxed_signal_stream(owner_stream, move |message| {
            let name = message
                .body()
                .deserialize::<(String, String, String)>()
                .ok()
                .map(|(name, _, _)| name);
            let relevant = match name.as_deref() {
                Some(UPOWER_DEST) => subs.battery,
                Some("net.hadess.PowerProfiles") | Some("org.freedesktop.UPower.PowerProfiles") => {
                    subs.profiles
                }
                _ => false,
            };
            relevant.then_some(BusEvent::Resync)
        }));
    }

    Ok(streams)
}

// ---------------------------------------------------------------------------
// Engine configuration and injectable backends
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Timers {
    cpu: Duration,
    brightness: Duration,
    brightness_absent: Duration,
    battery: Duration,
}

impl Timers {
    fn system() -> Self {
        Self {
            cpu: Duration::from_secs(1),
            brightness: Duration::from_secs(2),
            brightness_absent: Duration::from_secs(10),
            battery: Duration::from_secs(30),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct BrightnessWrite {
    device: String,
    path: PathBuf,
    units: u64,
    percent: u32,
}

#[derive(Clone)]
enum BrightnessWriter {
    System,
    #[cfg(test)]
    Recording {
        writes: Arc<Mutex<Vec<BrightnessWrite>>>,
        fail: Arc<Mutex<bool>>,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ProfileState {
    available: Vec<String>,
    active: Option<String>,
}

#[cfg(test)]
#[derive(Clone, Debug, Default)]
struct MemoryProfiles {
    available: Vec<String>,
    active: Option<String>,
    fail_read: bool,
    fail_write: bool,
    /// Recorded successful writes, newest last.
    writes: Vec<String>,
}

#[derive(Clone)]
enum ProfileBackend {
    System,
    #[cfg(test)]
    Memory(Arc<Mutex<MemoryProfiles>>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionAction {
    Logout,
    Suspend,
    Reboot,
    Shutdown,
}

impl SessionAction {
    const ALL: [Self; 4] = [Self::Logout, Self::Suspend, Self::Reboot, Self::Shutdown];

    fn parse(value: &str) -> Option<Self> {
        match value {
            "logout" | "log-out" => Some(Self::Logout),
            "suspend" => Some(Self::Suspend),
            "reboot" | "restart" => Some(Self::Reboot),
            "shutdown" | "shut-down" | "poweroff" | "power-off" => Some(Self::Shutdown),
            _ => None,
        }
    }

    fn id(self) -> &'static str {
        match self {
            Self::Logout => "logout",
            Self::Suspend => "suspend",
            Self::Reboot => "reboot",
            Self::Shutdown => "shutdown",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Logout => "Log out",
            Self::Suspend => "Suspend",
            Self::Reboot => "Restart",
            Self::Shutdown => "Shut down",
        }
    }

    fn confirm_title(self) -> &'static str {
        match self {
            Self::Logout => "Confirm log out",
            Self::Suspend => "Confirm suspend",
            Self::Reboot => "Confirm restart",
            Self::Shutdown => "Confirm shut down",
        }
    }

    fn message(self) -> &'static str {
        match self {
            Self::Logout => "Log out of the current session?",
            Self::Suspend => {
                "Suspend the system? Locking depends on the configured lock hook (for example swayidle/swaylock)."
            }
            Self::Reboot => "Restart the computer?",
            Self::Shutdown => "Shut down the computer?",
        }
    }

    fn failure_label(self) -> &'static str {
        match self {
            Self::Logout => "log out",
            Self::Suspend => "suspend",
            Self::Reboot => "restart",
            Self::Shutdown => "shut down",
        }
    }

    fn icon(self) -> &'static str {
        match self {
            Self::Logout => "system-log-out-symbolic",
            Self::Suspend => "weather-clear-night-symbolic",
            Self::Reboot => "system-reboot-symbolic",
            Self::Shutdown => "system-shutdown-symbolic",
        }
    }

    fn command(self, logout: LogoutCommand) -> (&'static str, &'static [&'static str]) {
        match self {
            Self::Logout => (logout.program, logout.args),
            // Going through systemctl lets configured logind before-sleep hooks (such as
            // swayidle/swaylock) run, without replacing them.
            Self::Suspend => ("systemctl", &["suspend"]),
            Self::Reboot => ("systemctl", &["reboot"]),
            Self::Shutdown => ("systemctl", &["poweroff"]),
        }
    }
}

#[derive(Clone)]
enum SessionRunner {
    System {
        logout: LogoutCommand,
    },
    #[cfg(test)]
    Recording {
        actions: Arc<Mutex<Vec<SessionAction>>>,
        fail: bool,
    },
}

async fn run_session_action(runner: &SessionRunner, action: SessionAction) -> Result<(), String> {
    match runner {
        SessionRunner::System { logout } => {
            let (program, args) = action.command(*logout);
            let mut command = tokio::process::Command::new(program);
            command
                .args(args)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true);
            let status = tokio::time::timeout(Duration::from_secs(10), command.status())
                .await
                .map_err(|_| format!("{program} timed out"))?
                .map_err(|e| format!("could not run {program}: {e}"))?;
            if status.success() {
                Ok(())
            } else {
                Err(format!("{program} failed"))
            }
        }
        #[cfg(test)]
        SessionRunner::Recording { actions, fail } => {
            actions.lock().unwrap().push(action);
            if *fail {
                Err("simulated failure".to_string())
            } else {
                Ok(())
            }
        }
    }
}

#[derive(Clone)]
struct Backend {
    brightness: BrightnessWriter,
    profiles: ProfileBackend,
    session: SessionRunner,
}

impl Backend {
    fn system(logout: LogoutCommand) -> Self {
        Self {
            brightness: BrightnessWriter::System,
            profiles: ProfileBackend::System,
            session: SessionRunner::System { logout },
        }
    }
}

#[derive(Clone)]
struct EngineEnv {
    paths: Paths,
    timers: Timers,
    backend: Backend,
    use_bus: bool,
}

impl EngineEnv {
    fn system(logout: LogoutCommand) -> Self {
        Self {
            paths: Paths::system(),
            timers: Timers::system(),
            backend: Backend::system(logout),
            use_bus: true,
        }
    }
}

// ---------------------------------------------------------------------------
// View construction
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
struct EngineState {
    config: Arc<Config>,
    panel: Option<String>,
    show_date: bool,
    battery_show_time: bool,
    cpu_prev: Option<CpuTimes>,
    cpu_usage: Option<f64>,
    cpu_count: usize,
    /// Last observed logical core IDs, retained while the power panel is closed
    /// so both closed snapshots and reopening show the full grid without waiting.
    cpu_core_ids: Vec<u32>,
    /// Whether the one-shot initial core-ID read has been attempted.
    cpu_ids_attempted: bool,
    demand: Demand,
    detail_times: Option<Vec<(u32, CpuTimes)>>,
    detail_usage: Vec<(u32, Option<f64>)>,
    detail_temp: Option<f64>,
    detail_loadavg: Option<[f64; 3]>,
    backlight: Option<BacklightDevice>,
    battery: Option<BatteryReading>,
    battery_error: Option<String>,
    profiles: ProfileState,
    profile_service: Option<usize>,
    profiles_error: Option<String>,
    notice: Option<Notice>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Notice {
    panel: String,
    message: String,
}

impl EngineState {
    fn set_notice(&mut self, panel: impl Into<String>, message: impl Into<String>) {
        self.notice = Some(Notice {
            panel: panel.into(),
            message: message.into(),
        });
    }

    fn clear_notice(&mut self, panel: &str) {
        if self.notice.as_ref().is_some_and(|n| n.panel == panel) {
            self.notice = None;
        }
    }

    fn notice_for(&self, panel: &str) -> Option<&str> {
        self.notice
            .as_ref()
            .filter(|n| n.panel == panel)
            .map(|n| n.message.as_str())
    }
}

fn color_or(cfg: &Config, key: &str, default: u32) -> u32 {
    cfg.colors.get(key).copied().unwrap_or(default)
}

fn profile_display(profile: &str) -> &str {
    match profile {
        "power-saver" => "Saver",
        "balanced" => "Balanced",
        "performance" => "Performance",
        other => other,
    }
}

fn profile_color(cfg: &Config, profile: &str) -> u32 {
    let default = match profile {
        "performance" => 0x922b32,
        "balanced" => 0x216694,
        "power-saver" => 0x14613f,
        _ => 0x353a41,
    };
    cfg.colors
        .get(&format!("profile.{profile}"))
        .copied()
        .or_else(|| cfg.colors.get("profile").copied())
        .unwrap_or(default)
}

fn profile_icon_name(profile: &str) -> Option<&'static str> {
    match profile {
        "power-saver" => Some("power-profile-power-saver-symbolic"),
        "balanced" => Some("power-profile-balanced-symbolic"),
        "performance" => Some("power-profile-performance-symbolic"),
        _ => None,
    }
}

fn profile_text_glyph(cfg: &Config, active: Option<&str>) -> Option<String> {
    match active {
        Some(profile) => cfg.icons.get(&format!("profile.{profile}")).cloned(),
        None => cfg.icons.get("profile").cloned(),
    }
}

const BRIGHTNESS_ICON: &str = "display-brightness-symbolic";

fn battery_detail_text(state: &EngineState) -> String {
    match &state.battery {
        Some(reading) => {
            let mut text = format!(
                "Battery: {}% \u{b7} {}",
                reading.percent,
                reading.status.label()
            );
            if let Some(seconds) = reading.seconds {
                match reading.status {
                    BatteryStatus::Discharging => {
                        text.push_str(&format!(" \u{b7} {} remaining", format_remaining(seconds)));
                    }
                    BatteryStatus::Charging => {
                        text.push_str(&format!(" \u{b7} {} until full", format_remaining(seconds)));
                    }
                    _ => {}
                }
            }
            text
        }
        None => match &state.battery_error {
            Some(error) => format!("Battery: {error}"),
            None => "No battery".to_string(),
        },
    }
}

fn brightness_panel(state: &EngineState) -> Panel {
    let mut rows = Vec::new();
    match &state.backlight {
        Some(device) => {
            rows.push(Row::Heading(format!("{}%", device.percent)));
            let buttons = vec![
                Item {
                    id: "brightness-down".to_string(),
                    text: "\u{2212}".to_string(),
                    tooltip: "Decrease brightness by 20 percentage points".to_string(),
                    left: Action::Send(
                        Command::new(Service::System, "brightness", "step").value(-20),
                    ),
                    ..Item::default()
                },
                Item {
                    id: "brightness-up".to_string(),
                    text: "+".to_string(),
                    tooltip: "Increase brightness by 20 percentage points".to_string(),
                    left: Action::Send(
                        Command::new(Service::System, "brightness", "step").value(20),
                    ),
                    ..Item::default()
                },
            ];
            rows.push(Row::Buttons(buttons));
            rows.push(Row::Slider {
                label: "Brightness".to_string(),
                value: device.percent as i32,
                min: 1,
                max: 100,
                command: Command::new(Service::System, "brightness", "set"),
            });
        }
        None => {
            rows.push(Row::Text("No backlight device".to_string()));
            rows.push(Row::Buttons(vec![
                Item {
                    id: "brightness-down".to_string(),
                    text: "\u{2212}".to_string(),
                    tooltip: "No backlight device".to_string(),
                    left: Action::None,
                    ..Item::default()
                },
                Item {
                    id: "brightness-up".to_string(),
                    text: "+".to_string(),
                    tooltip: "No backlight device".to_string(),
                    left: Action::None,
                    ..Item::default()
                },
            ]));
        }
    }
    if let Some(notice) = state.notice_for("brightness") {
        rows.push(Row::Text(notice.to_string()));
    }
    Panel {
        title: "Brightness".to_string(),
        radio: None,
        rows,
    }
}

fn cpu_rows(state: &EngineState) -> Vec<Row> {
    let mut rows = Vec::new();
    match state.cpu_usage {
        Some(usage) => rows.push(Row::Heading(format!(
            "CPU {}% total \u{b7} {} logical CPUs",
            cpu_percent(usage),
            state.cpu_count
        ))),
        None => rows.push(Row::Heading("CPU measuring\u{2026}".to_string())),
    }
    let temp_text = match state.detail_temp {
        Some(temp) => format!("Temperature: {temp:.0} \u{b0}C"),
        None => "Temperature: \u{2014}".to_string(),
    };
    rows.push(Row::Text(temp_text));
    let load_text = match state.detail_loadavg {
        Some([a, b, c]) => format!("Load average: {a:.2} / {b:.2} / {c:.2}"),
        None => "Load average: \u{2014}".to_string(),
    };
    rows.push(Row::Text(load_text));
    rows.push(Row::CpuGrid(cpu_grid(state)));
    rows
}

fn cpu_grid(state: &EngineState) -> Vec<(usize, Option<u32>)> {
    if let Some(times) = &state.detail_times {
        return times
            .iter()
            .enumerate()
            .map(|(index, (id, _))| {
                let usage = state
                    .detail_usage
                    .get(index)
                    .filter(|(usage_id, _)| usage_id == id)
                    .and_then(|(_, usage)| *usage)
                    .map(cpu_percent);
                (*id as usize, usage)
            })
            .collect();
    }
    state
        .cpu_core_ids
        .iter()
        .map(|id| (*id as usize, None))
        .collect()
}

fn profile_buttons(state: &EngineState) -> Vec<Item> {
    let known = [
        ("power-saver", "Saver"),
        ("balanced", "Balanced"),
        ("performance", "Performance"),
    ];
    let cfg = &state.config;
    known
        .into_iter()
        .map(|(id, label)| {
            let available = state.profiles.available.iter().any(|p| p == id);
            let active = state.profiles.active.as_deref() == Some(id);
            let mut item = Item {
                id: format!("profile-{id}"),
                text: label.to_string(),
                icon: profile_icon_name(id).map(|name| Icon::Name(name.to_string())),
                tooltip: if active {
                    format!("Active power profile: {label}")
                } else if available {
                    format!("Switch to {label} power profile")
                } else {
                    format!("{label} profile unavailable")
                },
                left: if available {
                    Action::Send(Command::new(Service::System, "profile", id))
                } else {
                    Action::None
                },
                ..Item::default()
            };
            if active {
                item.background = Some(profile_color(cfg, id));
                item.foreground = Some(0xffffff);
            } else if !available {
                item.foreground = Some(0x919aaa);
            }
            item
        })
        .collect()
}

fn session_buttons() -> Vec<Item> {
    SessionAction::ALL
        .iter()
        .map(|action| Item {
            id: format!("session-{}", action.id()),
            text: action.label().to_string(),
            icon: Some(Icon::Name(action.icon().to_string())),
            tooltip: format!("Open confirmation for {}", action.failure_label()),
            left: Action::Panel(format!("confirm-{}", action.id())),
            ..Item::default()
        })
        .collect()
}

fn power_panel(state: &EngineState) -> Panel {
    let mut rows = Vec::new();
    rows.push(Row::Text(battery_detail_text(state)));
    rows.push(Row::Buttons(profile_buttons(state)));
    if state.profiles.available.is_empty()
        && let Some(error) = &state.profiles_error
    {
        rows.push(Row::Text(format!("Power profiles unavailable: {error}")));
    }
    if let Some(notice) = state.notice_for("power") {
        rows.push(Row::Text(notice.to_string()));
    }
    // The first separator is the insertion point for the shell's refresh-rate
    // switch.
    rows.push(Row::Separator);
    rows.push(Row::Buttons(session_buttons()));
    rows.extend(cpu_rows(state));
    Panel {
        title: "Power".to_string(),
        radio: None,
        rows,
    }
}

fn confirm_panel(state: &EngineState, action: SessionAction) -> Panel {
    let mut rows = vec![
        Row::Text(action.message().to_string()),
        Row::Buttons(vec![
            Item {
                id: format!("confirm-cancel-{}", action.id()),
                text: "Cancel".to_string(),
                icon: Some(Icon::Name("process-stop-symbolic".to_string())),
                tooltip: "Cancel".to_string(),
                left: Action::Close,
                ..Item::default()
            },
            Item {
                id: format!("confirm-ok-{}", action.id()),
                text: "Confirm".to_string(),
                icon: Some(Icon::Name(action.icon().to_string())),
                tooltip: action.confirm_title().to_string(),
                left: Action::Send(Command::new(Service::System, "session", action.id())),
                ..Item::default()
            },
        ]),
    ];
    if let Some(notice) = state.notice_for(&format!("confirm-{}", action.id())) {
        rows.push(Row::Text(notice.to_string()));
    }
    Panel {
        title: action.confirm_title().to_string(),
        radio: None,
        rows,
    }
}

fn power_detail_text(state: &EngineState) -> String {
    let profile = state
        .profiles
        .active
        .as_deref()
        .map(profile_display)
        .map(str::to_string);
    match (&state.battery, profile) {
        (Some(reading), Some(profile)) => format!("{}% \u{b7} {profile}", reading.percent),
        (Some(reading), None) => format!("{}%", reading.percent),
        (None, profile) => {
            let fallback = state
                .battery_error
                .clone()
                .unwrap_or_else(|| "No battery".to_string());
            match profile {
                Some(profile) => format!("{fallback} \u{b7} {profile}"),
                None => fallback,
            }
        }
    }
}

fn power_item(state: &EngineState) -> Item {
    let cfg = &state.config;
    let active = state.profiles.active.as_deref();
    let custom_glyph = profile_text_glyph(cfg, active);
    let symbolic_icon = if custom_glyph.is_none() {
        active.and_then(profile_icon_name)
    } else {
        None
    };
    let fallback_glyph = if custom_glyph.is_some() || symbolic_icon.is_some() {
        None
    } else {
        Some("\u{2014}".to_string())
    };
    let text_glyph = custom_glyph.or(fallback_glyph);
    let base_fg = cfg
        .colors
        .get("power_fg")
        .copied()
        .or_else(|| cfg.colors.get("power.foreground").copied())
        .or_else(|| cfg.colors.get("profile.foreground").copied())
        .unwrap_or(0xffffff);
    let explicit_bg = cfg.colors.get("power").copied();
    let profile_bg = match active {
        Some(profile) => profile_color(cfg, profile),
        None => 0x353a41,
    };
    let mut background = explicit_bg.unwrap_or(profile_bg);
    let mut item = Item {
        id: "power".to_string(),
        left: Action::Panel("power".to_string()),
        right: Action::Send(Command::new(Service::System, "profile", "cycle-back")),
        icon: symbolic_icon.map(|name| Icon::Name(name.to_string())),
        ..Item::default()
    };
    item.detail = power_detail_text(state);

    let mut tooltip = String::new();
    let mut foreground = base_fg;
    match &state.battery {
        Some(reading) => {
            let value = if state.battery_show_time {
                reading
                    .seconds
                    .filter(|_| {
                        matches!(
                            reading.status,
                            BatteryStatus::Discharging | BatteryStatus::Charging
                        )
                    })
                    .map(format_remaining)
                    .unwrap_or_else(|| "\u{2014}".to_string())
            } else {
                reading.percent.to_string()
            };
            item.text = match &text_glyph {
                Some(glyph) => format!("{value} {glyph}"),
                None => value,
            };
            item.indicator = (reading.status == BatteryStatus::Charging).then_some(Indicator::On);
            item.middle = Action::Send(Command::new(Service::System, "battery", "toggle-time"));
            tooltip.push_str(&format!(
                "Battery {}% \u{b7} {}",
                reading.percent,
                reading.status.label()
            ));
            if let Some(seconds) = reading.seconds {
                match reading.status {
                    BatteryStatus::Discharging => {
                        tooltip
                            .push_str(&format!(" \u{b7} {} remaining", format_remaining(seconds)));
                    }
                    BatteryStatus::Charging => {
                        tooltip
                            .push_str(&format!(" \u{b7} {} until full", format_remaining(seconds)));
                    }
                    _ => {}
                }
            }
            if !reading.plugged && reading.percent <= 15 {
                tooltip.push_str(" \u{b7} Critical");
                foreground = cfg
                    .colors
                    .get("power.critical")
                    .or_else(|| cfg.colors.get("power_critical"))
                    .or_else(|| cfg.colors.get("battery.critical"))
                    .copied()
                    .unwrap_or(0xff6464);
                if explicit_bg.is_none() {
                    background = 0x171b22;
                }
            } else if !reading.plugged && reading.percent <= 30 {
                tooltip.push_str(" \u{b7} Low");
                foreground = cfg
                    .colors
                    .get("power.warning")
                    .or_else(|| cfg.colors.get("power_warning"))
                    .or_else(|| cfg.colors.get("battery.warning"))
                    .copied()
                    .unwrap_or(0xffc864);
                if explicit_bg.is_none() {
                    background = 0x171b22;
                }
            }
        }
        None => {
            item.text = match &text_glyph {
                Some(glyph) => format!("\u{2014} {glyph}"),
                None => "\u{2014}".to_string(),
            };
            item.indicator = None;
            item.middle = Action::None;
            tooltip.push_str(state.battery_error.as_deref().unwrap_or("No battery"));
        }
    }

    tooltip.push('\n');
    if let Some(profile) = active {
        tooltip.push_str(&format!("Power profile: {}", profile_display(profile)));
    } else if state.profiles_error.is_some() {
        tooltip.push_str("Power profiles unavailable");
    } else {
        tooltip.push_str("Power profile unavailable");
    }
    tooltip.push_str("\nRight-click cycles profiles backwards");
    if state.battery.is_some() {
        tooltip.push_str("\nMiddle-click toggles remaining time");
    }
    tooltip.push_str("\nLeft-click opens power controls");
    item.tooltip = tooltip;
    item.background = Some(background);
    item.foreground = Some(foreground);
    item
}

fn brightness_item(state: &EngineState) -> Item {
    let cfg = &state.config;
    let custom_glyph = cfg.icons.get("brightness").cloned();
    let mut item = Item {
        id: "brightness".to_string(),
        left: Action::Panel("brightness".to_string()),
        icon: if custom_glyph.is_none() {
            Some(Icon::Name(BRIGHTNESS_ICON.to_string()))
        } else {
            None
        },
        ..Item::default()
    };
    item.background = Some(color_or(cfg, "brightness", 0x35494b));
    item.foreground = Some(color_or(cfg, "brightness.foreground", 0xffffff));
    match &state.backlight {
        Some(device) => {
            item.text = match custom_glyph {
                Some(glyph) => format!("{} {glyph}", device.percent),
                None => device.percent.to_string(),
            };
            item.tooltip = format!("Brightness {}%", device.percent);
            item.detail = format!("{}%", device.percent);
            item.up = Action::Send(Command::new(Service::System, "brightness", "step").value(5));
            item.down = Action::Send(Command::new(Service::System, "brightness", "step").value(-5));
        }
        None => {
            item.text = match custom_glyph {
                Some(glyph) => format!("\u{2014} {glyph}"),
                None => "\u{2014}".to_string(),
            };
            item.tooltip = "No backlight device".to_string();
            item.detail = "No backlight device".to_string();
        }
    }
    item
}

fn clock_item(state: &EngineState, now: DateTime<Local>) -> Item {
    let cfg = &state.config;
    let text = if state.show_date {
        format_clock_date(now)
    } else {
        format_clock_time(now)
    };
    let mut item = Item {
        id: "clock".to_string(),
        text,
        tooltip: format_clock_tooltip(now),
        left: Action::Panel("calendar".to_string()),
        right: Action::Send(Command::new(Service::System, "clock", "toggle-date")),
        ..Item::default()
    };
    item.background = Some(color_or(cfg, "clock", 0x000000));
    item.foreground = Some(color_or(cfg, "clock.foreground", 0xffffff));
    item
}

fn build_view(state: &EngineState, now: DateTime<Local>) -> View {
    let mut view = View::default();
    view.item(power_item(state));
    view.item(brightness_item(state));
    view.item(clock_item(state, now));

    view.panels
        .insert("brightness".to_string(), brightness_panel(state));
    view.panels.insert("power".to_string(), power_panel(state));
    view.panels.insert(
        "calendar".to_string(),
        Panel {
            title: "Calendar".to_string(),
            radio: None,
            rows: vec![Row::Calendar],
        },
    );
    for action in SessionAction::ALL {
        view.panels.insert(
            format!("confirm-{}", action.id()),
            confirm_panel(state, action),
        );
    }
    view
}

// ---------------------------------------------------------------------------
// Engine loop
// ---------------------------------------------------------------------------

impl EngineState {
    async fn refresh_brightness(&mut self, env: &EngineEnv) {
        self.backlight = read_backlight_async(env.paths.clone()).await;
    }

    async fn refresh_battery(&mut self, env: &EngineEnv, bus: &Option<BusHandle>) {
        if let Some(bus) = bus
            && let Some(conn) = bus.get().await
            && let Some(reading) = read_upower_battery(&conn).await
        {
            self.battery = Some(reading);
            self.battery_error = None;
            return;
        }
        match read_sysfs_battery_async(env.paths.clone()).await {
            Ok(reading) => {
                self.battery = reading;
                self.battery_error = None;
            }
            Err(error) => {
                self.battery = None;
                self.battery_error = Some(error);
            }
        }
    }

    async fn refresh_profiles(
        &mut self,
        env: &EngineEnv,
        bus: &Option<BusHandle>,
    ) -> Result<(), String> {
        let result = match &env.backend.profiles {
            ProfileBackend::System => match bus {
                Some(bus) => match bus.get().await {
                    Some(conn) => read_profiles_dbus(&conn).await,
                    None => Err("System bus unavailable".to_string()),
                },
                None => Err("System bus unavailable".to_string()),
            },
            #[cfg(test)]
            ProfileBackend::Memory(memory) => {
                let guard = memory.lock().unwrap();
                if guard.fail_read {
                    Err("simulated read failure".to_string())
                } else {
                    Ok((
                        ProfileState {
                            available: guard.available.clone(),
                            active: guard.active.clone(),
                        },
                        0,
                    ))
                }
            }
        };
        match result {
            Ok((profiles, index)) => {
                self.profiles = profiles;
                self.profile_service = Some(index);
                self.profiles_error = None;
                Ok(())
            }
            Err(error) => {
                self.profiles = ProfileState::default();
                self.profile_service = None;
                self.profiles_error = Some(error.clone());
                Err(error)
            }
        }
    }

    async fn set_profile(
        &mut self,
        target: &str,
        env: &EngineEnv,
        bus: &Option<BusHandle>,
    ) -> bool {
        if target.is_empty() {
            return false;
        }
        if !self.profiles.available.iter().any(|p| p == target) {
            self.set_notice("power", format!("Power profile unavailable: {target}"));
            return true;
        }
        let result = match &env.backend.profiles {
            ProfileBackend::System => match bus {
                Some(bus) => match bus.get().await {
                    Some(conn) => match self.profile_service {
                        Some(index) => set_profile_dbus(&conn, index, target).await,
                        None => Err("No power profiles service".to_string()),
                    },
                    None => Err("System bus unavailable".to_string()),
                },
                None => Err("System bus unavailable".to_string()),
            },
            #[cfg(test)]
            ProfileBackend::Memory(memory) => {
                let mut guard = memory.lock().unwrap();
                if guard.fail_write {
                    Err("simulated write failure".to_string())
                } else {
                    guard.writes.push(target.to_string());
                    guard.active = Some(target.to_string());
                    Ok(())
                }
            }
        };
        match result {
            Ok(()) => {
                self.clear_notice("power");
                let _ = self.refresh_profiles(env, bus).await;
                true
            }
            Err(error) => {
                self.set_notice("power", format!("Could not set power profile: {error}"));
                true
            }
        }
    }

    async fn handle_brightness(
        &mut self,
        command: &Command,
        env: &EngineEnv,
        bus: &Option<BusHandle>,
    ) -> bool {
        if brightness_target(command, 0).is_none() {
            return false;
        }
        // Never compute a relative step from the last poll: the level may have
        // changed through hotkeys or another client since then.
        let Some(device) = read_backlight_async(env.paths.clone()).await else {
            self.backlight = None;
            self.set_notice("brightness", "No backlight device");
            return true;
        };
        self.backlight = Some(device.clone());
        let Some(target) = brightness_target(command, device.percent) else {
            return false;
        };
        let units = brightness_units(target, device.max);
        let write = BrightnessWrite {
            device: device.device.clone(),
            path: device.path.clone(),
            units,
            percent: target,
        };
        let result = match &env.backend.brightness {
            BrightnessWriter::System => {
                let mut result = Err("System bus unavailable".to_string());
                let mut connection = match bus {
                    Some(bus) => bus.get().await,
                    None => None,
                };
                if connection.is_none() {
                    // The subscription task is gated by module demand; an
                    // explicit brightness gesture may still use logind.
                    connection = tokio::time::timeout(
                        Duration::from_millis(800),
                        zbus::Connection::system(),
                    )
                    .await
                    .ok()
                    .and_then(Result::ok);
                }
                if let Some(conn) = connection {
                    let body = (
                        "backlight",
                        write.device.as_str(),
                        units.min(u64::from(u32::MAX)) as u32,
                    );
                    let future = conn.call_method(
                        Some("org.freedesktop.login1"),
                        "/org/freedesktop/login1/session/auto",
                        Some("org.freedesktop.login1.Session"),
                        "SetBrightness",
                        &body,
                    );
                    result = match tokio::time::timeout(Duration::from_millis(1500), future).await {
                        Ok(Ok(_)) => Ok(()),
                        Ok(Err(error)) => Err(error.to_string()),
                        Err(_) => Err("logind brightness write timed out".to_string()),
                    };
                }
                if result.is_err() {
                    result = write_sysfs_brightness(write.path.clone(), write.units).await;
                }
                result
            }
            #[cfg(test)]
            BrightnessWriter::Recording { writes, fail } => {
                writes.lock().unwrap().push(write.clone());
                if *fail.lock().unwrap() {
                    Err("simulated brightness failure".to_string())
                } else {
                    Ok(())
                }
            }
        };
        match result {
            Ok(()) => {
                self.clear_notice("brightness");
                match read_backlight_async(env.paths.clone()).await {
                    Some(device) => self.backlight = Some(device),
                    None => self.backlight = None,
                }
            }
            Err(error) => {
                self.set_notice("brightness", format!("Could not set brightness: {error}"));
            }
        }
        true
    }

    async fn handle_command(
        &mut self,
        command: &Command,
        env: &EngineEnv,
        bus: &Option<BusHandle>,
        timers: &mut TimerDeadlines,
    ) -> bool {
        // The runtime centrally sends "resume" after suspend.
        if command.verb == "resume" || command.target == "resume" {
            self.handle_resume(env, bus, timers).await;
            return true;
        }
        if command.service != Service::System {
            return false;
        }
        match command.verb.as_str() {
            "brightness" | "backlight" => {
                self.handle_brightness(command, env, bus).await;
                true
            }
            "profile" | "profiles" | "power-profile" => {
                let target = command.target.as_str();
                let chosen = match target {
                    "cycle-back" | "cycle-backwards" | "previous" | "back" => {
                        if self.profiles.available.is_empty() {
                            let _ = self.refresh_profiles(env, bus).await;
                        }
                        cycle_profile_backwards(
                            &self.profiles.available,
                            self.profiles.active.as_deref(),
                        )
                    }
                    "cycle" | "next" => {
                        if self.profiles.available.is_empty() {
                            let _ = self.refresh_profiles(env, bus).await;
                        }
                        cycle_profile_forwards(
                            &self.profiles.available,
                            self.profiles.active.as_deref(),
                        )
                    }
                    other => Some(other.to_string()),
                };
                match chosen {
                    Some(profile) if self.profiles.active.as_deref() != Some(profile.as_str()) => {
                        self.set_profile(&profile, env, bus).await
                    }
                    Some(_) => true,
                    None => {
                        if self.profiles.available.is_empty() {
                            self.set_notice("power", "Power profiles unavailable");
                        }
                        true
                    }
                }
            }
            "battery" => match command.target.as_str() {
                "toggle-time" | "toggle" | "time" => {
                    self.battery_show_time = !self.battery_show_time;
                    true
                }
                _ => false,
            },
            "clock" => match command.target.as_str() {
                "toggle-date" | "toggle" | "toggle-format" => {
                    self.show_date = !self.show_date;
                    true
                }
                _ => false,
            },
            "session" => {
                let Some(action) = SessionAction::parse(&command.target) else {
                    return false;
                };
                let active_confirm = self
                    .panel
                    .as_deref()
                    .filter(|panel| panel.starts_with("confirm-"))
                    .map(str::to_string);
                let notice_panel =
                    active_confirm.unwrap_or_else(|| format!("confirm-{}", action.id()));
                self.clear_notice("power");
                self.clear_notice(&notice_panel);
                if let Err(error) = run_session_action(&env.backend.session, action).await {
                    self.set_notice(
                        notice_panel,
                        format!("Could not {}: {error}", action.failure_label()),
                    );
                }
                true
            }
            _ => false,
        }
    }

    fn clear_detail(&mut self) {
        self.detail_times = None;
        self.detail_usage.clear();
        self.detail_temp = None;
        self.detail_loadavg = None;
    }

    async fn ensure_cpu_core_ids(&mut self, env: &EngineEnv) {
        if self.cpu_ids_attempted || !self.cpu_core_ids.is_empty() {
            return;
        }
        self.cpu_ids_attempted = true;
        if let Some(ids) = read_cpu_core_ids_async(env.paths.cpu_stat.clone()).await {
            self.cpu_core_ids = ids;
        }
    }

    fn clear_cpu_aggregate(&mut self) {
        self.cpu_prev = None;
        self.cpu_usage = None;
        self.cpu_count = 0;
    }

    async fn transition_demand(
        &mut self,
        old: Demand,
        new: Demand,
        env: &EngineEnv,
        bus: &Option<BusHandle>,
        timers: &mut TimerDeadlines,
    ) {
        let now = Instant::now();
        if new.needs_cpu_ids() {
            self.ensure_cpu_core_ids(env).await;
        }
        if new.cpu && !old.cpu {
            self.clear_cpu_aggregate();
            self.clear_detail();
            timers.cpu = now;
        } else if !new.cpu && old.cpu {
            self.clear_cpu_aggregate();
            self.clear_detail();
            timers.cpu = now + INFINITE_SLEEP;
        }
        if new.brightness && !old.brightness {
            self.backlight = None;
            self.refresh_brightness(env).await;
            let interval = if self.backlight.is_some() {
                env.timers.brightness
            } else {
                env.timers.brightness_absent
            };
            timers.brightness = now + interval;
        } else if !new.brightness && old.brightness {
            self.backlight = None;
            self.clear_notice("brightness");
            timers.brightness = now + INFINITE_SLEEP;
        }
        if new.battery && !old.battery {
            self.battery = None;
            self.battery_error = None;
            self.refresh_battery(env, bus).await;
        } else if !new.battery && old.battery {
            self.battery = None;
            self.battery_error = None;
        }
        if new.profile && !old.profile {
            self.profiles = ProfileState::default();
            self.profile_service = None;
            self.profiles_error = None;
            let _ = self.refresh_profiles(env, bus).await;
        } else if !new.profile && old.profile {
            self.profiles = ProfileState::default();
            self.profile_service = None;
            self.profiles_error = None;
            self.clear_notice("power");
        }
        let was_periodic = old.periodic_battery();
        let is_periodic = new.periodic_battery();
        if is_periodic && !was_periodic {
            timers.battery = now + env.timers.battery;
        } else if !is_periodic && was_periodic {
            timers.battery = now + INFINITE_SLEEP;
        }
        if new.clock && !old.clock {
            timers.clock = next_clock_deadline(Local::now());
        } else if !new.clock && old.clock {
            timers.clock = now + INFINITE_SLEEP;
        }
        self.demand = new;
    }

    async fn handle_resume(
        &mut self,
        env: &EngineEnv,
        bus: &Option<BusHandle>,
        timers: &mut TimerDeadlines,
    ) {
        let now = Instant::now();
        let demand = self.demand;
        if demand.brightness {
            self.refresh_brightness(env).await;
            let interval = if self.backlight.is_some() {
                env.timers.brightness
            } else {
                env.timers.brightness_absent
            };
            timers.brightness = now + interval;
        } else {
            timers.brightness = now + INFINITE_SLEEP;
        }
        if demand.battery {
            self.refresh_battery(env, bus).await;
        }
        if demand.profile {
            let _ = self.refresh_profiles(env, bus).await;
        }
        if demand.cpu {
            // Re-baseline with one fresh sample on the next CPU tick.
            self.clear_cpu_aggregate();
            self.clear_detail();
            timers.cpu = now;
        } else {
            timers.cpu = now + INFINITE_SLEEP;
        }
        timers.battery = if demand.periodic_battery() {
            now + env.timers.battery
        } else {
            now + INFINITE_SLEEP
        };
        timers.clock = if demand.clock {
            next_clock_deadline(Local::now())
        } else {
            now + INFINITE_SLEEP
        };
    }

    async fn sample_cpu(&mut self, env: &EngineEnv) {
        let sample = read_cpu_detail_async(env.paths.clone()).await;
        if let Some(stat) = sample.stat {
            self.cpu_count = stat.core_count;
            if let Some(aggregate) = stat.aggregate {
                if let Some(previous) = self.cpu_prev {
                    if aggregate.total > previous.total {
                        self.cpu_usage = Some(cpu_utilization(previous, aggregate));
                    } else if aggregate.total < previous.total {
                        self.cpu_usage = None;
                    }
                }
                self.cpu_prev = Some(aggregate);
            }
            let cores = stat.cores;
            self.cpu_core_ids = cores.iter().map(|(id, _)| *id).collect();
            self.detail_usage =
                next_core_usage(self.detail_times.as_deref(), &self.detail_usage, &cores);
            self.detail_times = Some(cores);
        }
        self.detail_temp = sample.temp;
        self.detail_loadavg = sample.loadavg;
    }
}

#[derive(Clone, Copy, Debug)]
struct TimerDeadlines {
    clock: Instant,
    cpu: Instant,
    brightness: Instant,
    battery: Instant,
}

fn publish_view(ctx: &Context, state: &EngineState) {
    ctx.publish(build_view(state, Local::now()));
}

async fn run_engine(ctx: Context, env: EngineEnv) {
    let (event_tx, event_rx) = mpsc::channel::<BusEvent>(64);
    let bus = env.use_bus.then(BusHandle::new);
    run_engine_loop(ctx, env, bus, event_rx, event_tx, None).await;
}

async fn run_engine_loop(
    mut ctx: Context,
    env: EngineEnv,
    bus: Option<BusHandle>,
    mut event_rx: mpsc::Receiver<BusEvent>,
    event_tx: mpsc::Sender<BusEvent>,
    mut bus_task: Option<AbortOnDrop>,
) {
    let initial_settings: Settings = ctx.settings.borrow_and_update().clone();
    let initial_demand = Demand::from_settings(&initial_settings);
    let mut state = EngineState {
        config: initial_settings.config.clone(),
        panel: initial_settings.panel.clone(),
        demand: initial_demand,
        ..EngineState::default()
    };

    if let Some(bus_handle) = &bus {
        let subs = initial_demand.subscriptions();
        if !subs.is_empty() && bus_task.is_none() {
            bus_task = Some(AbortOnDrop::new(tokio::spawn(run_bus_task(
                bus_handle.clone(),
                event_tx.clone(),
                subs,
            ))));
        }
    }

    // Initial reads only for modules and panels that currently need them.
    if initial_demand.brightness {
        state.refresh_brightness(&env).await;
    }
    if initial_demand.battery {
        state.refresh_battery(&env, &bus).await;
    }
    if initial_demand.profile {
        let _ = state.refresh_profiles(&env, &bus).await;
    }
    if initial_demand.needs_cpu_ids() {
        state.ensure_cpu_core_ids(&env).await;
    }
    publish_view(&ctx, &state);

    let start = Instant::now();
    let mut timers = TimerDeadlines {
        clock: if initial_demand.clock {
            next_clock_deadline(Local::now())
        } else {
            start + INFINITE_SLEEP
        },
        cpu: if initial_demand.cpu {
            start
        } else {
            start + INFINITE_SLEEP
        },
        brightness: if initial_demand.brightness {
            start
                + if state.backlight.is_some() {
                    env.timers.brightness
                } else {
                    env.timers.brightness_absent
                }
        } else {
            start + INFINITE_SLEEP
        },
        battery: if initial_demand.periodic_battery() {
            start + env.timers.battery
        } else {
            start + INFINITE_SLEEP
        },
    };

    let mut watch_settings = true;
    let mut watch_events = true;
    let mut deferred_command: Option<Command> = None;

    loop {
        enum LoopEvent {
            SettingsChanged,
            Command(Option<Command>),
            Bus(Option<BusEvent>),
            ClockTick,
            CpuTick,
            BrightnessTick,
            BatteryTick,
            None,
        }

        let event = if let Some(command) = deferred_command.take() {
            LoopEvent::Command(Some(command))
        } else {
            tokio::select! {
                changed = ctx.settings.changed(), if watch_settings => {
                    match changed {
                        Ok(()) => LoopEvent::SettingsChanged,
                        Err(_) => {
                            watch_settings = false;
                            LoopEvent::None
                        }
                    }
                }
                command = ctx.commands.recv() => LoopEvent::Command(command),
                bus_event = event_rx.recv(), if watch_events => {
                    match bus_event {
                        Some(event) => LoopEvent::Bus(Some(event)),
                        None => {
                            watch_events = false;
                            LoopEvent::None
                        }
                    }
                }
                _ = sleep_until(timers.clock) => LoopEvent::ClockTick,
                _ = sleep_until(timers.cpu) => LoopEvent::CpuTick,
                _ = sleep_until(timers.brightness) => LoopEvent::BrightnessTick,
                _ = sleep_until(timers.battery) => LoopEvent::BatteryTick,
            }
        };

        match event {
            LoopEvent::Command(None) => break,
            LoopEvent::None => {}
            LoopEvent::SettingsChanged => {
                let settings = ctx.settings.borrow_and_update().clone();
                let old_demand = state.demand;
                let new_demand = Demand::from_settings(&settings);
                let old_subs = old_demand.subscriptions();
                let new_subs = new_demand.subscriptions();
                if let Some(bus_handle) = &bus {
                    if old_subs != new_subs {
                        if let Some(task) = bus_task.take() {
                            drop(task);
                        }
                        bus_handle.set(None).await;
                    }
                    if !new_subs.is_empty() && bus_task.is_none() {
                        bus_task = Some(AbortOnDrop::new(tokio::spawn(run_bus_task(
                            bus_handle.clone(),
                            event_tx.clone(),
                            new_subs,
                        ))));
                    }
                }
                state.config = settings.config.clone();
                state.panel = settings.panel.clone();
                state
                    .transition_demand(old_demand, new_demand, &env, &bus, &mut timers)
                    .await;
            }
            LoopEvent::Command(Some(command)) => {
                let (command, deferred) = coalesce_queued_brightness(command, &mut ctx.commands);
                deferred_command = deferred;
                state
                    .handle_command(&command, &env, &bus, &mut timers)
                    .await;
            }
            LoopEvent::Bus(Some(event)) => match event {
                BusEvent::Battery => {
                    if state.demand.battery {
                        state.refresh_battery(&env, &bus).await;
                    }
                }
                BusEvent::Profiles => {
                    if state.demand.profile {
                        let _ = state.refresh_profiles(&env, &bus).await;
                    }
                }
                BusEvent::Resync => {
                    if state.demand.battery {
                        state.refresh_battery(&env, &bus).await;
                    }
                    if state.demand.profile {
                        let _ = state.refresh_profiles(&env, &bus).await;
                    }
                }
            },
            LoopEvent::Bus(None) => {}
            LoopEvent::ClockTick => {
                timers.clock = if state.demand.clock {
                    next_clock_deadline(Local::now())
                } else {
                    Instant::now() + INFINITE_SLEEP
                };
            }
            LoopEvent::CpuTick => {
                if state.demand.cpu {
                    state.sample_cpu(&env).await;
                    timers.cpu = Instant::now() + env.timers.cpu;
                } else {
                    state.clear_cpu_aggregate();
                    state.clear_detail();
                    timers.cpu = Instant::now() + INFINITE_SLEEP;
                }
            }
            LoopEvent::BrightnessTick => {
                if state.demand.brightness {
                    state.refresh_brightness(&env).await;
                    let interval = if state.backlight.is_some() {
                        env.timers.brightness
                    } else {
                        env.timers.brightness_absent
                    };
                    timers.brightness = Instant::now() + interval;
                } else {
                    timers.brightness = Instant::now() + INFINITE_SLEEP;
                }
            }
            LoopEvent::BatteryTick => {
                if state.demand.battery {
                    state.refresh_battery(&env, &bus).await;
                }
                if state.demand.profile {
                    let _ = state.refresh_profiles(&env, &bus).await;
                }
                timers.battery = if state.demand.periodic_battery() {
                    Instant::now() + env.timers.battery
                } else {
                    Instant::now() + INFINITE_SLEEP
                };
            }
        }

        publish_view(&ctx, &state);
    }

    // Explicit use keeps the guard and event sender alive across the loop's
    // await points so cancelling the engine future aborts the bus task.
    drop(event_tx);
    drop(bus_task);
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tempfile::TempDir;

    fn local_time(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> DateTime<Local> {
        Local
            .with_ymd_and_hms(year, month, day, hour, minute, 0)
            .single()
            .unwrap()
    }

    fn same_action(got: &Action, expected: &Action) -> bool {
        got == expected
    }

    fn same_command(got: &Command, expected: &Command) -> bool {
        got == expected
    }

    fn clock_only_config() -> Arc<Config> {
        let mut config = Config::default();
        config.bar.right = vec!["clock".to_string()];
        Arc::new(config)
    }

    fn power_config(extra: &[&str]) -> Arc<Config> {
        let mut config = Config::default();
        config.bar.right = std::iter::once("power".to_string())
            .chain(extra.iter().map(|module| module.to_string()))
            .collect();
        Arc::new(config)
    }

    fn row_cpu_grid(panel: &Panel) -> Vec<(usize, Option<u32>)> {
        panel
            .rows
            .iter()
            .find_map(|row| match row {
                Row::CpuGrid(grid) => Some(grid.clone()),
                _ => None,
            })
            .expect("CpuGrid row")
    }

    fn panel_has_text(panel: &Panel, needle: &str) -> bool {
        panel
            .rows
            .iter()
            .any(|row| matches!(row, Row::Text(text) if text.contains(needle)))
    }

    fn panel_heading_contains(panel: &Panel, needle: &str) -> bool {
        panel
            .rows
            .iter()
            .any(|row| matches!(row, Row::Heading(text) if text.contains(needle)))
    }

    #[test]
    fn cpu_parser_ignores_guest_and_handles_resets() {
        let a = parse_proc_stat(
            "cpu   100 0 0 100 0 0 0 0 0 0\ncpu0 50 0 0 50 0 0 0 0\nintr 1\n",
            true,
        );
        let b = parse_proc_stat(
            "cpu   120 0 0 170 10 0 0 0 10 0\ncpu0 60 0 0 80 5 0 0 0\n",
            true,
        );
        assert_eq!(
            a.aggregate.unwrap(),
            CpuTimes {
                total: 200,
                idle: 100
            }
        );
        assert_eq!(a.cores.len(), 1);
        assert_eq!(a.core_count, 1);
        assert!((cpu_utilization(a.aggregate.unwrap(), b.aggregate.unwrap()) - 0.2).abs() < 1e-9);
        let same = b.aggregate.unwrap();
        assert_eq!(cpu_utilization(same, same), 0.0);
        assert_eq!(cpu_utilization(same, a.aggregate.unwrap()), 0.0);
        assert!(parse_cpu_times_line("intr 123").is_none());
        assert!(parse_cpu_times_line("cpu 1 2 3").is_none());
        assert_eq!(cpu_percent(0.124), 12);
        assert_eq!(cpu_percent(2.0), 100);
        assert_eq!(cpu_percent(f64::NAN), 0);
    }

    #[test]
    fn cpu_parser_keeps_all_logical_cores() {
        let mut text = String::from("cpu 1 0 0 1 0 0 0 0\n");
        for i in 0..300 {
            text.push_str(&format!("cpu{i} 1 0 0 1 0 0 0 0\n"));
        }
        let parsed = parse_proc_stat(&text, true);
        assert_eq!(parsed.core_count, 300);
        assert_eq!(parsed.cores.len(), 300);
        assert_eq!(parsed.cores[0].0, 0);
        assert_eq!(parsed.cores[299].0, 299);
    }

    #[test]
    fn cpu_core_ids_from_stat_handles_missing_and_sparse_cores() {
        assert_eq!(
            cpu_core_ids_from_stat("cpu 1 0 0 1\ncpu0 1 0 0 1\ncpu2 1 0 0 1\nintr 1\n"),
            Some(vec![0, 2])
        );
        assert_eq!(cpu_core_ids_from_stat("cpu 1 0 0 1\nintr 1\n"), None);
        assert_eq!(cpu_core_ids_from_stat(""), None);
    }

    #[test]
    fn core_usage_stays_loading_until_measured_and_handles_hotplug() {
        let times = |total, idle| CpuTimes { total, idle };
        let first = vec![(0, times(200, 100)), (1, times(200, 100))];
        let initial = next_core_usage(None, &[], &first);
        assert_eq!(initial, vec![(0, None), (1, None)]);
        // Unchanged counters without a previous measurement stay loading.
        let unchanged = next_core_usage(Some(&first), &initial, &first);
        assert_eq!(unchanged, vec![(0, None), (1, None)]);

        let second = vec![(0, times(300, 150)), (1, times(300, 175))];
        let measured = next_core_usage(Some(&first), &initial, &second);
        assert_eq!(measured, vec![(0, Some(0.5)), (1, Some(0.25))]);
        // A core that did not advance keeps its previous measured value.
        let retained = next_core_usage(Some(&second), &measured, &second);
        assert_eq!(retained, measured);

        // Hotplug re-baselines every cell to loading instead of faking zeros.
        let hotplug = vec![
            (0, times(400, 200)),
            (1, times(400, 400)),
            (2, times(10, 5)),
        ];
        let reset = next_core_usage(Some(&second), &measured, &hotplug);
        assert_eq!(reset, vec![(0, None), (1, None), (2, None)]);
        let reset_counters = vec![(0, times(1, 0)), (1, times(1, 0)), (2, times(1, 0))];
        let reset = next_core_usage(Some(&hotplug), &reset, &reset_counters);
        assert_eq!(reset, vec![(0, None), (1, None), (2, None)]);
    }

    #[test]
    fn cpu_panel_rows_keep_placeholders_and_loading_grid_until_measured() {
        let mut state = base_state();
        state.demand.cpu = true;
        state.cpu_core_ids = vec![0, 1, 3];
        let rows = cpu_rows(&state);
        let row_count = rows.len();
        assert!(matches!(&rows[0], Row::Heading(text) if text.contains("CPU measuring")));
        assert!(
            rows.iter()
                .any(|row| matches!(row, Row::Text(text) if text == "Temperature: \u{2014}"))
        );
        assert!(
            rows.iter()
                .any(|row| matches!(row, Row::Text(text) if text == "Load average: \u{2014}"))
        );
        assert!(rows.last() == Some(&Row::CpuGrid(vec![(0, None), (1, None), (3, None)])));

        // First /proc/stat sample supplies core IDs with usage still loading.
        state.detail_times = Some(vec![
            (0, CpuTimes::default()),
            (1, CpuTimes::default()),
            (3, CpuTimes::default()),
        ]);
        state.detail_usage = vec![(0, None), (1, None), (3, None)];
        let rows = cpu_rows(&state);
        assert_eq!(rows.len(), row_count);
        assert!(rows.last() == Some(&Row::CpuGrid(vec![(0, None), (1, None), (3, None)])));

        // Measured values fill only known cells; summary and text rows remain.
        state.cpu_usage = Some(0.25);
        state.cpu_count = 3;
        state.detail_temp = Some(45.0);
        state.detail_loadavg = Some([0.42, 0.31, 0.25]);
        state.detail_usage = vec![(0, Some(0.1)), (1, Some(0.3)), (3, None)];
        let rows = cpu_rows(&state);
        assert_eq!(rows.len(), row_count);
        assert!(matches!(&rows[0], Row::Heading(text) if text.contains("CPU 25% total")));
        assert!(rows.last() == Some(&Row::CpuGrid(vec![(0, Some(10)), (1, Some(30)), (3, None)])));

        // Closed snapshots retain cached placeholders so opening cannot resize.
        state.demand.cpu = false;
        state.detail_times = None;
        state.detail_usage.clear();
        state.cpu_usage = None;
        state.cpu_count = 0;
        state.detail_temp = None;
        state.detail_loadavg = None;
        let rows = cpu_rows(&state);
        assert_eq!(rows.len(), row_count);
        assert!(rows.last() == Some(&Row::CpuGrid(vec![(0, None), (1, None), (3, None)])));
        state.cpu_core_ids.clear();
        let rows = cpu_rows(&state);
        assert_eq!(rows.len(), row_count);
        assert!(rows.last() == Some(&Row::CpuGrid(Vec::new())));
    }

    #[test]
    fn brightness_math_and_bounds() {
        assert_eq!(brightness_units(0, 1000), 1);
        assert_eq!(brightness_units(50, 1000), 500);
        assert_eq!(brightness_units(100, 1000), 1000);
        assert_eq!(brightness_units(200, 400), 400);
        assert_eq!(percent_from_units(0, 400), 0);
        assert_eq!(percent_from_units(200, 400), 50);
        assert_eq!(percent_from_units(999, 400), 100);
        assert_eq!(percent_from_units(5, 0), 0);
        assert_eq!(step_brightness(0, -20), 1);
        assert_eq!(step_brightness(0, 20), 20);
        assert_eq!(step_brightness(95, 20), 100);
        assert_eq!(step_brightness(100, 5), 100);
        assert_eq!(clamp_brightness_value(0), 1);
        assert_eq!(clamp_brightness_value(101), 100);
        assert!(validate_device_name("intel_backlight"));
        assert!(validate_device_name("amdgpu_bl0"));
        assert!(!validate_device_name("../etc"));
        assert!(!validate_device_name(".."));
        assert!(!validate_device_name(""));
    }

    #[test]
    fn brightness_command_targets() {
        let step = Command::new(Service::System, "brightness", "step").value(5);
        assert_eq!(brightness_target(&step, 50), Some(55));
        let down = Command::new(Service::System, "brightness", "step").value(-20);
        assert_eq!(brightness_target(&down, 0), Some(1));
        let set = Command::new(Service::System, "brightness", "set").value(150);
        assert_eq!(brightness_target(&set, 50), Some(100));
        let set_low = Command::new(Service::System, "brightness", "set").value(-4);
        assert_eq!(brightness_target(&set_low, 50), Some(1));
        let unknown = Command::new(Service::System, "brightness", "wat");
        assert_eq!(brightness_target(&unknown, 50), None);
    }

    #[test]
    fn battery_parsing_status_and_times() {
        let up = parse_upower_battery(true, 2, 49.6, 2, 7200, 0).unwrap();
        assert_eq!(up.percent, 50);
        assert_eq!(up.status, BatteryStatus::Discharging);
        assert!(!up.plugged);
        assert_eq!(up.seconds, Some(7200));
        let up_full = parse_upower_battery(true, 2, 100.0, 4, 0, 0).unwrap();
        assert_eq!(up_full.status, BatteryStatus::Full);
        assert!(up_full.plugged);
        assert_eq!(up_full.seconds, None);
        assert!(parse_upower_battery(false, 2, 50.0, 2, 10, 0).is_none());
        assert!(parse_upower_battery(true, 1, 50.0, 2, 10, 0).is_none());
        assert!(parse_upower_battery(true, 2, f64::NAN, 2, 10, 0).is_none());

        let sys =
            parse_sysfs_battery("80", "Discharging", Some("5400"), None, None, false).unwrap();
        assert_eq!(sys.percent, 80);
        assert_eq!(sys.status, BatteryStatus::Discharging);
        assert_eq!(sys.seconds, Some(5400));
        assert!(!sys.plugged);
        let charging =
            parse_sysfs_battery("42", "Charging", None, Some("1800"), None, false).unwrap();
        assert!(charging.plugged);
        assert_eq!(charging.seconds, Some(1800));
        let unknown = parse_sysfs_battery("70", "Unknown", None, None, Some(600), true).unwrap();
        assert!(unknown.plugged);
        assert_eq!(unknown.seconds, None);
        let fallback =
            parse_sysfs_battery("70", "Discharging", None, None, Some(600), false).unwrap();
        assert_eq!(fallback.seconds, Some(600));
        assert!(parse_sysfs_battery("nope", "Discharging", None, None, None, false).is_err());
        assert_eq!(format_remaining(7200), "2:00");
        assert_eq!(format_remaining(5400), "1:30");
        assert_eq!(format_remaining(30), "0:01");
        assert_eq!(format_remaining(3600 * 26), "26:00");
    }

    #[test]
    fn battery_charging_fallback_uses_remaining_charge_and_missing_full_is_unknown() {
        let energy = TempDir::new().unwrap();
        fs::write(energy.path().join("energy_now"), "45000000\n").unwrap();
        fs::write(energy.path().join("energy_full"), "50000000\n").unwrap();
        fs::write(energy.path().join("power_now"), "10000000\n").unwrap();
        // (50 Wh - 45 Wh) / 10 W = 0.5 h = 1800 s.
        assert_eq!(
            battery_fallback_seconds(energy.path(), BatteryStatus::Charging),
            Some(1800)
        );
        assert_eq!(
            battery_fallback_seconds(energy.path(), BatteryStatus::Discharging),
            Some(16200)
        );

        let charge = TempDir::new().unwrap();
        fs::write(charge.path().join("charge_now"), "4500\n").unwrap();
        fs::write(charge.path().join("charge_full"), "5000\n").unwrap();
        fs::write(charge.path().join("current_now"), "1000\n").unwrap();
        assert_eq!(
            battery_fallback_seconds(charge.path(), BatteryStatus::Charging),
            Some(1800)
        );
        assert_eq!(
            battery_fallback_seconds(charge.path(), BatteryStatus::Discharging),
            Some(16200)
        );

        let missing_full = TempDir::new().unwrap();
        fs::write(missing_full.path().join("energy_now"), "45000000\n").unwrap();
        fs::write(missing_full.path().join("power_now"), "10000000\n").unwrap();
        assert_eq!(
            battery_fallback_seconds(missing_full.path(), BatteryStatus::Charging),
            None
        );
        assert_eq!(
            battery_fallback_seconds(missing_full.path(), BatteryStatus::Discharging),
            Some(16200)
        );
    }

    #[test]
    fn profile_cycles_and_formatting() {
        let available = vec![
            "power-saver".to_string(),
            "balanced".to_string(),
            "performance".to_string(),
        ];
        assert_eq!(
            cycle_profile_backwards(&available, Some("balanced")).as_deref(),
            Some("power-saver")
        );
        assert_eq!(
            cycle_profile_backwards(&available, Some("power-saver")).as_deref(),
            Some("performance")
        );
        assert_eq!(
            cycle_profile_forwards(&available, Some("performance")).as_deref(),
            Some("power-saver")
        );
        assert_eq!(cycle_profile_backwards(&[], Some("balanced")), None);
    }

    #[test]
    fn clock_formatting_and_tick_alignment() {
        let afternoon = local_time(2026, 12, 17, 14, 5);
        assert_eq!(format_clock_time(afternoon), "2:05 PM");
        assert_eq!(
            format_clock_time(local_time(2026, 12, 17, 18, 14)),
            "6:14 PM"
        );
        assert_eq!(format_clock_time(local_time(2026, 12, 17, 9, 5)), "9:05 AM");
        assert_eq!(format_clock_date(afternoon), "2026-12-17");
        assert!(format_clock_tooltip(afternoon).contains("2026"));
        assert!(format_clock_tooltip(afternoon).contains("December"));
        let midnight = local_time(2026, 12, 17, 0, 0);
        assert_eq!(format_clock_time(midnight), "12:00 AM");
        let noon = local_time(2026, 12, 17, 12, 0);
        assert_eq!(format_clock_time(noon), "12:00 PM");
        assert_eq!(next_clock_delay(0, 0), Duration::from_millis(60_005));
        assert_eq!(next_clock_delay(59, 999_000_000), Duration::from_millis(6));
        assert_eq!(
            next_clock_delay(30, 500_000_000),
            Duration::from_millis(29_505)
        );
    }

    #[test]
    fn demand_is_derived_from_configured_modules_and_panels() {
        let base = Settings {
            panel_epoch: 0,
            config: clock_only_config(),
            panel: None,
        };
        let demand = Demand::from_settings(&base);
        assert!(demand.clock);
        assert!(!demand.cpu && !demand.brightness && !demand.battery && !demand.profile);
        assert!(demand.subscriptions().is_empty());

        let power_module = Settings {
            panel_epoch: 0,
            config: power_config(&["clock"]),
            panel: None,
        };
        let demand = Demand::from_settings(&power_module);
        assert!(demand.battery && demand.profile);
        assert!(!demand.cpu, "bar power module must not sample CPU");
        assert!(!demand.brightness);
        assert_eq!(
            demand.subscriptions(),
            Subscriptions {
                battery: true,
                profiles: true
            }
        );

        let power_panel = Settings {
            panel_epoch: 0,
            config: base.config.clone(),
            panel: Some("power".to_string()),
        };
        let demand = Demand::from_settings(&power_panel);
        assert!(demand.cpu && demand.battery && demand.profile);
        assert!(!demand.brightness);
        assert!(demand.subscriptions().battery && demand.subscriptions().profiles);

        let brightness_panel = Settings {
            panel_epoch: 0,
            config: base.config.clone(),
            panel: Some("brightness".to_string()),
        };
        let demand = Demand::from_settings(&brightness_panel);
        assert!(demand.brightness);
        assert!(!demand.cpu && !demand.battery && !demand.profile);
        assert!(demand.subscriptions().is_empty());

        let main_panel = Settings {
            panel_epoch: 0,
            config: base.config.clone(),
            panel: Some("main".to_string()),
        };
        let demand = Demand::from_settings(&main_panel);
        assert!(demand.brightness && demand.battery && demand.profile);
        assert!(!demand.cpu, "dashboard must not wake hidden CPU sampling");
        assert!(demand.clock);

        let all = Demand::from_settings(&Settings::default());
        assert!(all.brightness && all.battery && all.profile && all.clock);
        assert!(!all.cpu);
        assert!(all.subscriptions().battery && all.subscriptions().profiles);
    }

    fn base_state() -> EngineState {
        EngineState {
            config: Arc::new(Config::default()),
            ..EngineState::default()
        }
    }

    #[test]
    fn initial_view_contains_full_service_contract() {
        let state = base_state();
        let view = build_view(&state, local_time(2026, 12, 17, 14, 5));
        assert_eq!(view.items.len(), 3);
        for key in ["power", "brightness", "clock"] {
            let items = view.items.get(key).expect("module item");
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].id, key);
        }
        for key in ["cpu", "battery", "profile"] {
            assert!(!view.items.contains_key(key), "module {key} removed");
            assert!(!view.panels.contains_key(key), "panel {key} removed");
        }
        for key in ["brightness", "power", "calendar"] {
            assert!(view.panels.contains_key(key), "panel {key}");
        }
        let calendar = &view.panels["calendar"];
        assert!(calendar.rows == vec![Row::Calendar]);
        assert_eq!(view.items["clock"][0].text, "2:05 PM");
        assert!(same_action(
            &view.items["clock"][0].left,
            &Action::Panel("calendar".to_string())
        ));
        assert!(same_action(
            &view.items["clock"][0].right,
            &Action::Send(Command::new(Service::System, "clock", "toggle-date"))
        ));
        assert_eq!(view.items["clock"][0].background, Some(0x000000));
        assert_eq!(
            view.items["clock"][0].tooltip,
            format_clock_tooltip(local_time(2026, 12, 17, 14, 5))
        );

        let power = &view.items["power"][0];
        assert_eq!(power.text, "\u{2014} \u{2014}");
        assert!(same_action(
            &power.left,
            &Action::Panel("power".to_string())
        ));
        assert!(same_action(
            &power.right,
            &Action::Send(Command::new(Service::System, "profile", "cycle-back"))
        ));
        assert!(!power.detail.is_empty());
        assert!(same_action(
            &view.items["brightness"][0].left,
            &Action::Panel("brightness".to_string())
        ));
    }

    #[test]
    fn power_item_combines_battery_and_profile_without_battery_glyph() {
        let mut state = base_state();
        state.profiles = ProfileState {
            available: vec![
                "power-saver".to_string(),
                "balanced".to_string(),
                "performance".to_string(),
            ],
            active: Some("balanced".to_string()),
        };
        state.battery = Some(BatteryReading {
            percent: 80,
            status: BatteryStatus::Discharging,
            plugged: false,
            seconds: Some(5400),
        });
        let view = build_view(&state, local_time(2026, 12, 17, 14, 5));
        let item = &view.items["power"][0];
        // Numeric percentage first, then the shared symbolic profile icon (no font glyph).
        assert_eq!(item.text, "80");
        assert!(matches!(
            item.icon.as_ref(),
            Some(Icon::Name(name)) if name == "power-profile-balanced-symbolic"
        ));
        assert!(!item.text.contains('\u{f09f}') && !item.text.contains('\u{f0a0}'));
        assert!(!item.text.contains('\u{f24e}'));
        assert_eq!(item.indicator, None);
        assert!(same_action(&item.left, &Action::Panel("power".to_string())));
        assert!(same_action(
            &item.right,
            &Action::Send(Command::new(Service::System, "profile", "cycle-back"))
        ));
        assert!(same_action(
            &item.middle,
            &Action::Send(Command::new(Service::System, "battery", "toggle-time"))
        ));
        assert_eq!(item.background, Some(0x216694));
        assert_eq!(item.foreground, Some(0xffffff));
        assert_eq!(item.detail, "80% \u{b7} Balanced");
        assert!(item.tooltip.contains("Battery 80%"));
        assert!(item.tooltip.contains("Discharging"));
        assert!(item.tooltip.contains("1:30 remaining"));
        assert!(item.tooltip.contains("Power profile: Balanced"));
        assert!(item.tooltip.contains("Middle-click toggles remaining time"));

        state.battery_show_time = true;
        let view = build_view(&state, local_time(2026, 12, 17, 14, 5));
        assert_eq!(view.items["power"][0].text, "1:30");
        assert!(matches!(
            view.items["power"][0].icon.as_ref(),
            Some(Icon::Name(name)) if name == "power-profile-balanced-symbolic"
        ));
        state.battery.as_mut().unwrap().seconds = None;
        let view = build_view(&state, local_time(2026, 12, 17, 14, 5));
        assert_eq!(view.items["power"][0].text, "\u{2014}");
        assert_eq!(view.items["power"][0].detail, "80% \u{b7} Balanced");
        assert!(view.items["power"][0].tooltip.contains("Battery 80%"));
        state.battery.as_mut().unwrap().seconds = Some(5400);
        state.battery_show_time = false;
        state.profiles.active = None;
        let view = build_view(&state, local_time(2026, 12, 17, 14, 5));
        assert_eq!(view.items["power"][0].detail, "80%");
        state.profiles.active = Some("balanced".to_string());

        // Indicator is only shown while the battery is actually charging.
        state.battery_show_time = false;
        for (status, expected) in [
            (BatteryStatus::Charging, Some(Indicator::On)),
            (BatteryStatus::Discharging, None),
            (BatteryStatus::Full, None),
            (BatteryStatus::NotCharging, None),
            (BatteryStatus::Empty, None),
            (BatteryStatus::Unknown, None),
        ] {
            state.battery.as_mut().unwrap().status = status;
            state.battery.as_mut().unwrap().plugged = status.implies_plugged().unwrap_or(false);
            let view = build_view(&state, local_time(2026, 12, 17, 14, 5));
            assert_eq!(view.items["power"][0].indicator, expected);
        }

        // Warning and critical thresholds keep their foreground colours.
        state.battery = Some(BatteryReading {
            percent: 25,
            status: BatteryStatus::Discharging,
            plugged: false,
            seconds: None,
        });
        let view = build_view(&state, local_time(2026, 12, 17, 14, 5));
        assert_eq!(view.items["power"][0].foreground, Some(0xffc864));
        assert_eq!(view.items["power"][0].background, Some(0x171b22));
        assert!(view.items["power"][0].tooltip.contains("Low"));
        state.battery.as_mut().unwrap().percent = 15;
        let view = build_view(&state, local_time(2026, 12, 17, 14, 5));
        assert_eq!(view.items["power"][0].foreground, Some(0xff6464));
        assert_eq!(view.items["power"][0].background, Some(0x171b22));
        assert!(view.items["power"][0].tooltip.contains("Critical"));
        state.battery.as_mut().unwrap().status = BatteryStatus::Charging;
        state.battery.as_mut().unwrap().plugged = true;
        let view = build_view(&state, local_time(2026, 12, 17, 14, 5));
        assert_eq!(view.items["power"][0].foreground, Some(0xffffff));
        assert_eq!(view.items["power"][0].background, Some(0x216694));
        assert_eq!(view.items["power"][0].indicator, Some(Indicator::On));

        // No battery: fallback dash, controls and profile buttons stay usable.
        state.battery = None;
        state.battery_error = None;
        let view = build_view(&state, local_time(2026, 12, 17, 14, 5));
        let item = &view.items["power"][0];
        assert_eq!(item.text, "\u{2014}");
        assert!(matches!(
            item.icon.as_ref(),
            Some(Icon::Name(name)) if name == "power-profile-balanced-symbolic"
        ));
        assert_eq!(item.indicator, None);
        assert!(same_action(&item.left, &Action::Panel("power".to_string())));
        assert!(same_action(
            &item.right,
            &Action::Send(Command::new(Service::System, "profile", "cycle-back"))
        ));
        assert!(same_action(&item.middle, &Action::None));
        assert_eq!(item.detail, "No battery \u{b7} Balanced");
        assert!(item.tooltip.contains("No battery"));
        let Row::Buttons(buttons) = &view.panels["power"].rows[1] else {
            panic!("profile buttons");
        };
        assert!(matches!(&buttons[1].left, Action::Send(cmd) if cmd.verb == "profile"));
    }

    #[test]
    fn upower_pending_charge_is_not_charging_for_power_indicator() {
        let mut state = base_state();
        state.profiles.active = Some("balanced".to_string());

        let charging = parse_upower_battery(true, 2, 80.0, 1, 0, 1800).unwrap();
        assert_eq!(charging.status, BatteryStatus::Charging);
        assert_eq!(charging.seconds, Some(1800));
        state.battery = Some(charging);
        let view = build_view(&state, local_time(2026, 12, 17, 14, 5));
        assert_eq!(view.items["power"][0].indicator, Some(Indicator::On));

        // UPower state 5 (pending charge) waits at the threshold and is not
        // actually charging, so the green indicator must stay off.
        let pending = parse_upower_battery(true, 2, 80.0, 5, 0, 1800).unwrap();
        assert_eq!(pending.status, BatteryStatus::NotCharging);
        assert!(pending.plugged);
        assert_eq!(pending.seconds, None);
        state.battery = Some(pending);
        let view = build_view(&state, local_time(2026, 12, 17, 14, 5));
        assert_eq!(view.items["power"][0].indicator, None);
        assert_eq!(view.items["power"][0].text, "80");
        assert!(view.items["power"][0].tooltip.contains("Not charging"));
        assert!(!view.items["power"][0].tooltip.contains("until full"));
    }

    #[test]
    fn power_profile_icons_and_default_palette_are_shared_between_bar_and_panel() {
        for (profile, icon, bg) in [
            (
                "power-saver",
                "power-profile-power-saver-symbolic",
                0x14613f,
            ),
            ("balanced", "power-profile-balanced-symbolic", 0x216694),
            (
                "performance",
                "power-profile-performance-symbolic",
                0x922b32,
            ),
        ] {
            let mut state = base_state();
            state.profiles = ProfileState {
                available: vec![
                    "power-saver".to_string(),
                    "balanced".to_string(),
                    "performance".to_string(),
                ],
                active: Some(profile.to_string()),
            };
            state.battery = Some(BatteryReading {
                percent: 80,
                status: BatteryStatus::Discharging,
                plugged: false,
                seconds: None,
            });
            let view = build_view(&state, local_time(2026, 12, 17, 14, 5));
            let item = &view.items["power"][0];
            assert_eq!(item.text, "80");
            assert!(matches!(
                item.icon.as_ref(),
                Some(Icon::Name(name)) if name == icon
            ));
            assert_eq!(item.background, Some(bg));
            let Row::Buttons(buttons) = &view.panels["power"].rows[1] else {
                panic!("profile buttons");
            };
            let button = buttons
                .iter()
                .find(|button| button.id == format!("profile-{profile}"))
                .unwrap();
            assert!(matches!(
                button.icon.as_ref(),
                Some(Icon::Name(name)) if name == icon
            ));
            assert_eq!(button.background, Some(bg));
        }

        // Custom profile colors are honored in both the bar and the panel.
        let mut state = base_state();
        state.profiles = ProfileState {
            available: vec!["balanced".to_string()],
            active: Some("balanced".to_string()),
        };
        state.battery = Some(BatteryReading {
            percent: 80,
            status: BatteryStatus::Discharging,
            plugged: false,
            seconds: None,
        });
        let mut config = Config::default();
        config
            .colors
            .insert("profile.balanced".to_string(), 0x334455);
        state.config = Arc::new(config);
        let view = build_view(&state, local_time(2026, 12, 17, 14, 5));
        assert_eq!(view.items["power"][0].background, Some(0x334455));
        let Row::Buttons(buttons) = &view.panels["power"].rows[1] else {
            panic!("profile buttons");
        };
        assert_eq!(
            buttons
                .iter()
                .find(|button| button.id == "profile-balanced")
                .unwrap()
                .background,
            Some(0x334455)
        );

        // Explicit custom text glyph overrides are preserved on the bar;
        // the specific profile override wins over the generic fallback.
        let mut config = Config::default();
        config
            .icons
            .insert("profile.balanced".to_string(), "P".to_string());
        config.icons.insert("profile".to_string(), "G".to_string());
        state.config = Arc::new(config);
        let view = build_view(&state, local_time(2026, 12, 17, 14, 5));
        assert_eq!(view.items["power"][0].text, "80 P");
        assert!(view.items["power"][0].icon.is_none());
        let Row::Buttons(buttons) = &view.panels["power"].rows[1] else {
            panic!("profile buttons");
        };
        assert!(matches!(
            buttons
                .iter()
                .find(|button| button.id == "profile-balanced")
                .unwrap()
                .icon
                .as_ref(),
            Some(Icon::Name(name)) if name == "power-profile-balanced-symbolic"
        ));

        // The generic fallback applies only when there is no active profile.
        let mut config = Config::default();
        config.icons.insert("profile".to_string(), "G".to_string());
        state.config = Arc::new(config);
        state.profiles.active = Some("balanced".to_string());
        let view = build_view(&state, local_time(2026, 12, 17, 14, 5));
        assert_eq!(view.items["power"][0].text, "80");
        assert!(matches!(
            view.items["power"][0].icon.as_ref(),
            Some(Icon::Name(name)) if name == "power-profile-balanced-symbolic"
        ));

        state.profiles.active = None;
        let view = build_view(&state, local_time(2026, 12, 17, 14, 5));
        assert_eq!(view.items["power"][0].text, "80 G");
        assert!(view.items["power"][0].icon.is_none());
    }

    #[test]
    fn power_panel_orders_sections_and_includes_cpu_grid() {
        let mut state = base_state();
        state.profiles = ProfileState {
            available: vec![
                "power-saver".to_string(),
                "balanced".to_string(),
                "performance".to_string(),
            ],
            active: Some("balanced".to_string()),
        };
        state.battery = Some(BatteryReading {
            percent: 80,
            status: BatteryStatus::Discharging,
            plugged: false,
            seconds: Some(5400),
        });
        state.cpu_usage = Some(0.2);
        state.cpu_count = 2;
        state.detail_temp = Some(45.0);
        state.detail_loadavg = Some([0.42, 0.31, 0.25]);
        state.detail_times = Some(vec![(0, CpuTimes::default()), (1, CpuTimes::default())]);
        state.detail_usage = vec![(0, Some(0.1)), (1, Some(0.3))];
        let view = build_view(&state, local_time(2026, 12, 17, 14, 5));
        let panel = &view.panels["power"];
        assert!(matches!(&panel.rows[0], Row::Text(text) if text.contains("Battery: 80%")));
        let Row::Buttons(profiles) = &panel.rows[1] else {
            panic!("profile buttons");
        };
        assert!(matches!(
            profiles[1].icon.as_ref(),
            Some(Icon::Name(name)) if name == "power-profile-balanced-symbolic"
        ));
        let separator = panel
            .rows
            .iter()
            .position(|row| matches!(row, Row::Separator))
            .expect("first separator");
        assert_eq!(separator, 2);
        let Row::Buttons(session) = &panel.rows[separator + 1] else {
            panic!("session actions");
        };
        assert!(
            session
                .iter()
                .all(|item| matches!(item.icon.as_ref(), Some(Icon::Name(_))))
        );
        assert!(matches!(&session[3].left, Action::Panel(id) if id == "confirm-shutdown"));
        assert!(panel_heading_contains(panel, "CPU 20% total"));
        assert!(panel_heading_contains(panel, "2 logical CPUs"));
        assert!(panel_has_text(panel, "Temperature: 45"));
        assert!(panel_has_text(panel, "Load average: 0.42 / 0.31 / 0.25"));
        assert!(
            panel
                .rows
                .last()
                .is_some_and(|row| row == &Row::CpuGrid(vec![(0, Some(10)), (1, Some(30))]))
        );
        assert!(!view.panels.contains_key("cpu"));
    }

    const TEST_LOGOUT: LogoutCommand = LogoutCommand {
        program: "fake-logout",
        args: &["--end-session", "--now"],
    };

    #[test]
    fn injected_logout_command_is_used_only_for_logout() {
        for logout in [
            TEST_LOGOUT,
            LogoutCommand {
                program: "other-logout",
                args: &[],
            },
        ] {
            assert_eq!(
                SessionAction::Logout.command(logout),
                (logout.program, logout.args)
            );
            for (action, verb) in [
                (SessionAction::Suspend, "suspend"),
                (SessionAction::Reboot, "reboot"),
                (SessionAction::Shutdown, "poweroff"),
            ] {
                assert_eq!(action.command(logout), ("systemctl", &[verb][..]));
            }
        }
    }

    #[test]
    fn disabled_buttons_and_confirmed_session_actions_in_views() {
        let mut state = base_state();
        state.profiles = ProfileState {
            available: vec!["balanced".to_string()],
            active: Some("balanced".to_string()),
        };
        let view = build_view(&state, local_time(2026, 12, 17, 14, 5));
        let power = &view.panels["power"];
        let Row::Buttons(profile_buttons) = &power.rows[1] else {
            panic!("profile buttons row");
        };
        let find = |id: &str| profile_buttons.iter().find(|i| i.id == id).unwrap();
        assert!(same_action(
            &find("profile-power-saver").left,
            &Action::None
        ));
        assert!(same_action(
            &find("profile-performance").left,
            &Action::None
        ));
        assert!(matches!(find("profile-balanced").left, Action::Send(_)));
        assert_eq!(find("profile-balanced").background, Some(0x216694));
        assert!(matches!(
            find("profile-balanced").icon.as_ref(),
            Some(Icon::Name(name)) if name == "power-profile-balanced-symbolic"
        ));

        let session = power
            .rows
            .iter()
            .find_map(|row| match row {
                Row::Buttons(buttons)
                    if buttons.iter().any(|item| item.id.starts_with("session-")) =>
                {
                    Some(buttons)
                }
                _ => None,
            })
            .expect("session buttons");
        for item in session {
            assert!(matches!(item.left, Action::Panel(ref id) if id.starts_with("confirm-")));
            assert!(matches!(item.icon.as_ref(), Some(Icon::Name(_))));
            let Action::Panel(panel_id) = &item.left else {
                unreachable!()
            };
            let confirm = view.panels.get(panel_id).expect("confirmation panel");
            let Row::Buttons(buttons) = &confirm.rows[1] else {
                panic!("confirm buttons");
            };
            assert!(same_action(&buttons[0].left, &Action::Close));
            assert!(matches!(&buttons[1].left, Action::Send(cmd) if cmd.verb == "session"));
            assert!(matches!(buttons[0].icon.as_ref(), Some(Icon::Name(_))));
            assert!(matches!(buttons[1].icon.as_ref(), Some(Icon::Name(_))));
        }
        // Suspend goes through systemctl so configured logind before-sleep
        // hooks (such as swayidle/swaylock) still run, without guaranteeing one.
        assert_eq!(
            SessionAction::Suspend.command(TEST_LOGOUT),
            ("systemctl", &["suspend"][..])
        );
        let suspend_message = SessionAction::Suspend.message();
        assert!(suspend_message.contains("depends on the configured lock hook"));
        assert!(suspend_message.contains("swaylock"));
        assert!(!suspend_message.contains("will lock"));

        // No backlight device: buttons are present but disabled.
        let brightness = &view.panels["brightness"];
        let Row::Buttons(ref buttons) = brightness.rows[1] else {
            panic!("brightness buttons");
        };
        assert!(buttons.iter().all(|b| same_action(&b.left, &Action::None)));
        assert!(
            brightness
                .rows
                .iter()
                .all(|row| !matches!(row, Row::Slider { .. }))
        );

        // The sole power item always opens the power panel, even with no
        // battery and no profiles.
        assert!(same_action(
            &view.items["power"][0].left,
            &Action::Panel("power".to_string())
        ));
        assert!(same_action(
            &view.items["power"][0].right,
            &Action::Send(Command::new(Service::System, "profile", "cycle-back"))
        ));
    }

    #[test]
    fn power_item_honors_explicit_power_colors_with_active_profile() {
        let mut state = base_state();
        state.profiles = ProfileState {
            available: vec![
                "power-saver".to_string(),
                "balanced".to_string(),
                "performance".to_string(),
            ],
            active: Some("balanced".to_string()),
        };
        state.battery = Some(BatteryReading {
            percent: 80,
            status: BatteryStatus::Discharging,
            plugged: false,
            seconds: None,
        });

        let mut config = Config::default();
        config.colors.insert("power".to_string(), 0x203040);
        config.colors.insert("power_fg".to_string(), 0xddeeff);
        state.config = Arc::new(config);
        let view = build_view(&state, local_time(2026, 12, 17, 14, 5));
        let item = &view.items["power"][0];
        assert_eq!(item.background, Some(0x203040));
        assert_eq!(item.foreground, Some(0xddeeff));

        // Prior support for the power.foreground key remains.
        let mut config = Config::default();
        config.colors.insert("power".to_string(), 0x203040);
        config
            .colors
            .insert("power.foreground".to_string(), 0x123456);
        state.config = Arc::new(config);
        let view = build_view(&state, local_time(2026, 12, 17, 14, 5));
        let item = &view.items["power"][0];
        assert_eq!(item.background, Some(0x203040));
        assert_eq!(item.foreground, Some(0x123456));

        // Warning/critical text still overrides explicit foreground config;
        // an explicit power background is respected even at low battery.
        let mut config = Config::default();
        config.colors.insert("power".to_string(), 0x203040);
        config.colors.insert("power_fg".to_string(), 0xddeeff);
        state.config = Arc::new(config);
        state.battery.as_mut().unwrap().percent = 30;
        let view = build_view(&state, local_time(2026, 12, 17, 14, 5));
        assert_eq!(view.items["power"][0].background, Some(0x203040));
        assert_eq!(view.items["power"][0].foreground, Some(0xffc864));
        state.battery.as_mut().unwrap().percent = 15;
        let view = build_view(&state, local_time(2026, 12, 17, 14, 5));
        assert_eq!(view.items["power"][0].background, Some(0x203040));
        assert_eq!(view.items["power"][0].foreground, Some(0xff6464));
    }

    #[test]
    fn warning_background_uses_dark_default_across_profiles_and_boundaries() {
        for profile in ["power-saver", "performance", "balanced"] {
            let normal_bg: u32 = match profile {
                "power-saver" => 0x14613f,
                "performance" => 0x922b32,
                _ => 0x216694,
            };
            let mut state = base_state();
            state.profiles = ProfileState {
                available: vec![profile.to_string()],
                active: Some(profile.to_string()),
            };
            for (percent, expected_bg, expected_fg) in [
                (31, normal_bg, 0xffffff),
                (30, 0x171b22, 0xffc864),
                (16, 0x171b22, 0xffc864),
                (15, 0x171b22, 0xff6464),
                (0, 0x171b22, 0xff6464),
            ] {
                state.battery = Some(BatteryReading {
                    percent,
                    status: BatteryStatus::Discharging,
                    plugged: false,
                    seconds: None,
                });
                let view = build_view(&state, local_time(2026, 12, 17, 14, 5));
                assert_eq!(
                    view.items["power"][0].background,
                    Some(expected_bg),
                    "{profile} at {percent}%"
                );
                assert_eq!(
                    view.items["power"][0].foreground,
                    Some(expected_fg),
                    "{profile} at {percent}%"
                );
            }

            // Plugged-in charging at a low percentage is not a warning.
            state.battery = Some(BatteryReading {
                percent: 15,
                status: BatteryStatus::Charging,
                plugged: true,
                seconds: Some(60),
            });
            let view = build_view(&state, local_time(2026, 12, 17, 14, 5));
            assert_eq!(view.items["power"][0].background, Some(normal_bg));
            assert_eq!(view.items["power"][0].foreground, Some(0xffffff));

            // Custom warning text colours are retained behind the warning text.
            let mut config = Config::default();
            config.colors.insert("power.warning".to_string(), 0xabcdef);
            config.colors.insert("power.critical".to_string(), 0x123456);
            state.config = Arc::new(config);
            state.battery = Some(BatteryReading {
                percent: 30,
                status: BatteryStatus::Discharging,
                plugged: false,
                seconds: None,
            });
            let view = build_view(&state, local_time(2026, 12, 17, 14, 5));
            assert_eq!(view.items["power"][0].background, Some(0x171b22));
            assert_eq!(view.items["power"][0].foreground, Some(0xabcdef));
            state.battery.as_mut().unwrap().percent = 15;
            let view = build_view(&state, local_time(2026, 12, 17, 14, 5));
            assert_eq!(view.items["power"][0].background, Some(0x171b22));
            assert_eq!(view.items["power"][0].foreground, Some(0x123456));
        }
    }

    #[test]
    fn brightness_panel_has_slider_and_enabled_buttons_with_device() {
        let mut state = base_state();
        state.backlight = Some(BacklightDevice {
            device: "intel_backlight".to_string(),
            path: PathBuf::from("/tmp/test-backlight"),
            max: 100,
            percent: 50,
        });
        let view = build_view(&state, local_time(2026, 12, 17, 14, 5));
        let panel = &view.panels["brightness"];
        let slider = panel.rows.iter().find_map(|row| match row {
            Row::Slider {
                value,
                min,
                max,
                command,
                ..
            } => Some((*value, *min, *max, command.clone())),
            _ => None,
        });
        let (value, min, max, command) = slider.expect("slider");
        assert_eq!((value, min, max), (50, 1, 100));
        assert!(same_command(
            &command,
            &Command::new(Service::System, "brightness", "set")
        ));
        assert_eq!(view.items["brightness"][0].text, "50");
        assert!(matches!(
            view.items["brightness"][0].icon.as_ref(),
            Some(Icon::Name(name)) if name == "display-brightness-symbolic"
        ));
        assert_eq!(view.items["brightness"][0].detail, "50%");
        assert!(matches!(view.items["brightness"][0].up, Action::Send(_)));
        assert!(matches!(view.items["brightness"][0].down, Action::Send(_)));

        // Custom text glyph override is preserved instead of the default icon.
        let mut config = Config::default();
        config
            .icons
            .insert("brightness".to_string(), "S".to_string());
        let mut state = base_state();
        state.backlight = Some(BacklightDevice {
            device: "intel_backlight".to_string(),
            path: PathBuf::from("/tmp/test-backlight"),
            max: 100,
            percent: 50,
        });
        state.config = Arc::new(config);
        let view = build_view(&state, local_time(2026, 12, 17, 14, 5));
        assert_eq!(view.items["brightness"][0].text, "50 S");
        assert!(view.items["brightness"][0].icon.is_none());
        assert!(matches!(view.items["brightness"][0].up, Action::Send(_)));
        assert!(matches!(view.items["brightness"][0].down, Action::Send(_)));
    }

    // ---- Engine integration tests over temporary files and mock backends ----

    struct TestEnv {
        _dir: TempDir,
        env: EngineEnv,
        backlight_file: PathBuf,
        cpu_file: PathBuf,
        battery_dir: PathBuf,
        brightness_writes: Arc<Mutex<Vec<BrightnessWrite>>>,
        brightness_fail: Arc<Mutex<bool>>,
        profiles: Arc<Mutex<MemoryProfiles>>,
        session_actions: Arc<Mutex<Vec<SessionAction>>>,
    }

    impl TestEnv {
        fn new() -> Self {
            let dir = TempDir::new().unwrap();
            let root = dir.path();
            let backlight_dir = root.join("backlight");
            let device_dir = backlight_dir.join("intel_backlight");
            fs::create_dir_all(&device_dir).unwrap();
            let backlight_file = device_dir.join("brightness");
            fs::write(&backlight_file, "0\n").unwrap();
            fs::write(device_dir.join("max_brightness"), "100\n").unwrap();

            let hwmon_dir = root.join("hwmon");
            let hwmon0 = hwmon_dir.join("hwmon0");
            fs::create_dir_all(&hwmon0).unwrap();
            fs::write(hwmon0.join("name"), "coretemp\n").unwrap();
            fs::write(hwmon0.join("temp1_input"), "45000\n").unwrap();

            let cpu_file = root.join("stat");
            fs::write(
                &cpu_file,
                "cpu  100 0 0 100 0 0 0 0\ncpu0 50 0 0 50 0 0 0 0\ncpu1 50 0 0 50 0 0 0 0\n",
            )
            .unwrap();
            let loadavg = root.join("loadavg");
            fs::write(&loadavg, "0.42 0.31 0.25 1/100 1234\n").unwrap();

            let battery_dir = root.join("power_supply");
            let bat0 = battery_dir.join("BAT0");
            fs::create_dir_all(&bat0).unwrap();
            fs::write(bat0.join("capacity"), "80\n").unwrap();
            fs::write(bat0.join("status"), "Discharging\n").unwrap();
            fs::write(bat0.join("time_to_empty_now"), "5400\n").unwrap();

            let brightness_writes = Arc::new(Mutex::new(Vec::new()));
            let brightness_fail = Arc::new(Mutex::new(false));
            let profiles = Arc::new(Mutex::new(MemoryProfiles {
                available: vec![
                    "power-saver".to_string(),
                    "balanced".to_string(),
                    "performance".to_string(),
                ],
                active: Some("balanced".to_string()),
                ..MemoryProfiles::default()
            }));
            let session_actions = Arc::new(Mutex::new(Vec::new()));

            let env = EngineEnv {
                paths: Paths {
                    cpu_stat: cpu_file.clone(),
                    cpu_loadavg: loadavg,
                    hwmon: hwmon_dir,
                    backlight: backlight_dir,
                    power_supply: battery_dir.clone(),
                },
                timers: Timers {
                    cpu: Duration::from_millis(20),
                    brightness: Duration::from_millis(20),
                    brightness_absent: Duration::from_millis(20),
                    battery: Duration::from_secs(3600),
                },
                backend: Backend {
                    brightness: BrightnessWriter::Recording {
                        writes: brightness_writes.clone(),
                        fail: brightness_fail.clone(),
                    },
                    profiles: ProfileBackend::Memory(profiles.clone()),
                    session: SessionRunner::Recording {
                        actions: session_actions.clone(),
                        fail: false,
                    },
                },
                use_bus: false,
            };
            Self {
                _dir: dir,
                env,
                backlight_file,
                cpu_file,
                battery_dir,
                brightness_writes,
                brightness_fail,
                profiles,
                session_actions,
            }
        }
    }

    fn start_engine(
        env: EngineEnv,
    ) -> (
        mpsc::Sender<Command>,
        watch::Sender<Settings>,
        watch::Receiver<Arc<View>>,
        tokio::task::JoinHandle<()>,
    ) {
        start_engine_with_settings(env, Settings::default())
    }

    fn start_engine_with_settings(
        env: EngineEnv,
        settings: Settings,
    ) -> (
        mpsc::Sender<Command>,
        watch::Sender<Settings>,
        watch::Receiver<Arc<View>>,
        tokio::task::JoinHandle<()>,
    ) {
        let (settings_tx, settings_rx) = watch::channel(settings);
        let (updates_tx, updates_rx) = watch::channel(Arc::new(View::default()));
        let (commands_tx, commands_rx) = mpsc::channel(64);
        let ctx = Context {
            settings: settings_rx,
            updates: updates_tx,
            commands: commands_rx,
        };
        let handle = tokio::spawn(run_engine(ctx, env));
        (commands_tx, settings_tx, updates_rx, handle)
    }

    fn start_engine_with_queued_commands(
        env: EngineEnv,
        queued: Vec<Command>,
        settings: Settings,
    ) -> (
        mpsc::Sender<Command>,
        watch::Sender<Settings>,
        watch::Receiver<Arc<View>>,
        tokio::task::JoinHandle<()>,
    ) {
        let (settings_tx, settings_rx) = watch::channel(settings);
        let (updates_tx, updates_rx) = watch::channel(Arc::new(View::default()));
        let (commands_tx, commands_rx) = mpsc::channel(64);
        for command in queued {
            commands_tx.try_send(command).expect("queue command");
        }
        let ctx = Context {
            settings: settings_rx,
            updates: updates_tx,
            commands: commands_rx,
        };
        let handle = tokio::spawn(run_engine(ctx, env));
        (commands_tx, settings_tx, updates_rx, handle)
    }

    async fn wait_view(
        rx: &mut watch::Receiver<Arc<View>>,
        description: &str,
        predicate: impl Fn(&View) -> bool,
    ) -> Arc<View> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            {
                let current = rx.borrow_and_update().clone();
                if predicate(&current) {
                    return current;
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for view: {description}"
            );
            match tokio::time::timeout(remaining.min(Duration::from_millis(200)), rx.changed())
                .await
            {
                Ok(Ok(())) => {}
                Ok(Err(_)) => panic!("view channel closed while waiting for {description}"),
                Err(_) => {}
            }
        }
    }

    fn send(commands: &mpsc::Sender<Command>, command: Command) {
        commands.try_send(command).expect("send command");
    }

    fn settings_with(config: Arc<Config>, panel: Option<&str>) -> Settings {
        Settings {
            panel_epoch: 0,
            config,
            panel: panel.map(str::to_string),
        }
    }

    async fn wait_brightness_writes(test: &TestEnv, count: usize) -> Vec<BrightnessWrite> {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let writes = test.brightness_writes.lock().unwrap().clone();
            if writes.len() >= count {
                return writes;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {count} brightness writes"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn zero_brightness_is_never_written_by_reads_or_resume() {
        let test = TestEnv::new();
        let (commands, settings, mut updates, handle) = start_engine(test.env.clone());

        let view = wait_view(&mut updates, "initial brightness", |v| {
            v.items
                .get("brightness")
                .is_some_and(|items| items[0].text.starts_with('0'))
        })
        .await;
        assert!(view.panels.contains_key("power"));
        assert!(!view.panels.contains_key("cpu"));
        let slider = view.panels["brightness"]
            .rows
            .iter()
            .find_map(|row| match row {
                Row::Slider {
                    value, min, max, ..
                } => Some((*value, *min, *max)),
                _ => None,
            })
            .expect("brightness slider");
        assert_eq!(slider, (0, 1, 100));

        // Opening the panel and refreshing must not write back a passive zero.
        settings
            .send(settings_with(
                Arc::new(Config::default()),
                Some("brightness"),
            ))
            .unwrap();
        // Let several brightness poll timers run.
        tokio::time::sleep(Duration::from_millis(90)).await;
        settings
            .send(settings_with(Arc::new(Config::default()), None))
            .unwrap();
        send(&commands, Command::new(Service::System, "resume", ""));
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            test.brightness_writes.lock().unwrap().is_empty(),
            "reads, ticks, refresh and resume must never write backlight"
        );

        // Explicit step while the reading is zero must clamp to 1 and write.
        send(
            &commands,
            Command::new(Service::System, "brightness", "step").value(-20),
        );
        let writes = wait_brightness_writes(&test, 1).await;
        let write = writes[0].clone();
        assert_eq!(write.percent, 1);
        assert_eq!(write.units, 1);
        assert_eq!(write.device, "intel_backlight");

        drop(commands);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("exit on closed command channel")
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn explicit_gestures_write_clamped_values_and_slider_uses_value() {
        let test = TestEnv::new();
        fs::write(&test.backlight_file, "500\n").unwrap();
        fs::write(
            test.env
                .paths
                .backlight
                .join("intel_backlight/max_brightness"),
            "1000\n",
        )
        .unwrap();
        let (commands, _settings, mut updates, handle) = start_engine(test.env.clone());

        wait_view(&mut updates, "50 percent", |v| {
            v.items
                .get("brightness")
                .is_some_and(|items| items[0].text.starts_with("50"))
        })
        .await;

        send(
            &commands,
            Command::new(Service::System, "brightness", "set").value(150),
        );
        let writes = wait_brightness_writes(&test, 1).await;
        let first = writes[0].clone();
        assert_eq!(first.percent, 100);
        assert_eq!(first.units, 1000);

        send(
            &commands,
            Command::new(Service::System, "brightness", "step").value(20),
        );
        let writes = wait_brightness_writes(&test, 2).await;
        // The mock does not change the device file, so the confirm re-read still
        // reports 50 and a +20 step targets 70.
        assert_eq!(writes[1].percent, 70);
        assert_eq!(writes[1].units, 700);

        drop(commands);
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[test]
    fn brightness_coalescing_boundaries_preserve_order_and_non_set_commands() {
        let set = |value: i32| Command::new(Service::System, "brightness", "set").value(value);

        // A queued burst of slider sets collapses to the newest command.
        let (tx, mut rx) = mpsc::channel(16);
        for value in [10, 20, 30, 40] {
            tx.try_send(set(value)).unwrap();
        }
        let first = rx.try_recv().unwrap();
        let (coalesced, deferred) = coalesce_queued_brightness(first, &mut rx);
        assert_eq!(coalesced.value, 40);
        assert!(deferred.is_none());
        assert!(rx.try_recv().is_err());

        // A non-matching command stops the burst and is kept for next iteration;
        // later queued commands remain in order behind it.
        let (tx, mut rx) = mpsc::channel(16);
        tx.try_send(set(10)).unwrap();
        tx.try_send(set(20)).unwrap();
        tx.try_send(Command::new(Service::System, "brightness", "step").value(5))
            .unwrap();
        tx.try_send(set(40)).unwrap();
        let first = rx.try_recv().unwrap();
        let (coalesced, deferred) = coalesce_queued_brightness(first, &mut rx);
        assert_eq!(coalesced.value, 20);
        let deferred = deferred.expect("step deferred");
        assert_eq!(deferred.target, "step");
        assert_eq!(deferred.value, 5);
        assert_eq!(rx.try_recv().unwrap().value, 40);
        // Deferred relative command is never coalesced even with queued sets.
        let (tx, mut rx) = mpsc::channel(8);
        tx.try_send(Command::new(Service::System, "brightness", "step").value(5))
            .unwrap();
        tx.try_send(set(99)).unwrap();
        let first = rx.try_recv().unwrap();
        let (coalesced, deferred) = coalesce_queued_brightness(first, &mut rx);
        assert_eq!(coalesced.target, "step");
        assert!(deferred.is_none());
        assert_eq!(rx.try_recv().unwrap().value, 99);

        // Other services and non-brightness barriers break the coalescing run.
        let (tx, mut rx) = mpsc::channel(16);
        tx.try_send(set(10)).unwrap();
        tx.try_send(Command::new(Service::Audio, "brightness", "set").value(20))
            .unwrap();
        tx.try_send(Command::new(Service::System, "clock", "toggle-date"))
            .unwrap();
        let first = rx.try_recv().unwrap();
        let (coalesced, deferred) = coalesce_queued_brightness(first, &mut rx);
        assert_eq!(coalesced.value, 10);
        let deferred = deferred.expect("barrier deferred");
        assert_eq!(deferred.service, Service::Audio);
        assert_eq!(rx.try_recv().unwrap().verb, "clock");

        // Relative step first does not look ahead or drain queued sets.
        let (tx, mut rx) = mpsc::channel(16);
        tx.try_send(Command::new(Service::System, "brightness", "step").value(5))
            .unwrap();
        tx.try_send(set(20)).unwrap();
        let first = rx.try_recv().unwrap();
        let (coalesced, deferred) = coalesce_queued_brightness(first, &mut rx);
        assert_eq!(coalesced.target, "step");
        assert!(deferred.is_none());
        assert_eq!(rx.try_recv().unwrap().value, 20);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn queued_slider_sets_coalesce_to_newest_brightness_write() {
        let test = TestEnv::new();
        fs::write(&test.backlight_file, "50\n").unwrap();
        let set = |value: i32| Command::new(Service::System, "brightness", "set").value(value);
        let (commands, _settings, _updates, handle) = start_engine_with_queued_commands(
            test.env.clone(),
            vec![set(10), set(20), set(30), set(40)],
            Settings::default(),
        );
        let writes = wait_brightness_writes(&test, 1).await;
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].percent, 40);
        assert_eq!(writes[0].units, 40);
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(test.brightness_writes.lock().unwrap().len(), 1);
        drop(commands);
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn brightness_burst_boundary_preserves_step_and_later_set_order() {
        let test = TestEnv::new();
        fs::write(&test.backlight_file, "50\n").unwrap();
        let (commands, _settings, _updates, handle) = start_engine_with_queued_commands(
            test.env.clone(),
            vec![
                Command::new(Service::System, "brightness", "set").value(10),
                Command::new(Service::System, "brightness", "set").value(20),
                Command::new(Service::System, "brightness", "step").value(5),
                Command::new(Service::System, "brightness", "set").value(40),
            ],
            Settings::default(),
        );
        let writes = wait_brightness_writes(&test, 3).await;
        assert_eq!(
            writes.iter().map(|write| write.percent).collect::<Vec<_>>(),
            vec![20, 55, 40]
        );
        assert_eq!(
            writes.iter().map(|write| write.units).collect::<Vec<_>>(),
            vec![20, 55, 40]
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(test.brightness_writes.lock().unwrap().len(), 3);
        drop(commands);
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn relative_step_first_is_not_coalesced_and_later_set_burst_is() {
        let test = TestEnv::new();
        fs::write(&test.backlight_file, "50\n").unwrap();
        let (commands, _settings, _updates, handle) = start_engine_with_queued_commands(
            test.env.clone(),
            vec![
                Command::new(Service::System, "brightness", "step").value(5),
                Command::new(Service::System, "brightness", "set").value(10),
                Command::new(Service::System, "brightness", "set").value(20),
            ],
            Settings::default(),
        );
        let writes = wait_brightness_writes(&test, 2).await;
        assert_eq!(
            writes.iter().map(|write| write.percent).collect::<Vec<_>>(),
            vec![55, 20]
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(test.brightness_writes.lock().unwrap().len(), 2);
        drop(commands);
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn relative_brightness_rereads_device_and_skips_unavailable() {
        let mut test = TestEnv::new();
        test.env.timers.brightness = Duration::from_secs(3600);
        test.env.timers.brightness_absent = Duration::from_secs(3600);
        fs::write(
            test.env
                .paths
                .backlight
                .join("intel_backlight/max_brightness"),
            "1000\n",
        )
        .unwrap();
        fs::write(&test.backlight_file, "500\n").unwrap();
        let (commands, _settings, mut updates, handle) = start_engine(test.env.clone());
        wait_view(&mut updates, "initial 50", |v| {
            v.items
                .get("brightness")
                .is_some_and(|items| items[0].text.starts_with("50"))
        })
        .await;

        // Change the level between polls. Cached state still says 50%, but the
        // relative step must re-read 20% and write 40% (not 70%).
        fs::write(&test.backlight_file, "200\n").unwrap();
        send(
            &commands,
            Command::new(Service::System, "brightness", "step").value(20),
        );
        let writes = wait_brightness_writes(&test, 1).await;
        let write = writes[0].clone();
        assert_eq!(write.percent, 40);
        assert_eq!(write.units, 400);
        wait_view(&mut updates, "fresh cached level", |v| {
            v.items
                .get("brightness")
                .is_some_and(|items| items[0].text.starts_with("20"))
        })
        .await;

        // Device disappears between polls: the gesture is skipped, not sent
        // against a stale device or cached level.
        fs::remove_file(&test.backlight_file).unwrap();
        send(
            &commands,
            Command::new(Service::System, "brightness", "step").value(20),
        );
        wait_view(&mut updates, "brightness unavailable", |v| {
            v.items
                .get("brightness")
                .is_some_and(|items| items[0].text.starts_with('\u{2014}'))
        })
        .await;
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(test.brightness_writes.lock().unwrap().len(), 1);
        drop(commands);
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn profile_commands_and_disabled_buttons() {
        let test = TestEnv::new();
        let (commands, _settings, mut updates, handle) = start_engine(test.env.clone());

        wait_view(&mut updates, "profiles loaded", |v| {
            v.panels.get("power").is_some_and(|p| {
                p.rows.iter().any(|r| matches!(
                    r,
                    Row::Buttons(bs) if bs.iter().any(|b| b.id == "profile-balanced" && b.background == Some(0x216694))
                ))
            })
        })
        .await;

        send(
            &commands,
            Command::new(Service::System, "profile", "cycle-back"),
        );
        wait_view(&mut updates, "power saver active", |v| {
            v.panels
                .get("power")
                .is_some_and(|p| p.rows.iter().any(|r| matches!(r, Row::Buttons(bs) if bs.iter().any(|b| b.id == "profile-power-saver" && b.background == Some(0x14613f)))))
        })
        .await;
        assert_eq!(
            test.profiles.lock().unwrap().active.as_deref(),
            Some("power-saver")
        );

        send(
            &commands,
            Command::new(Service::System, "profile", "performance"),
        );
        wait_view(&mut updates, "performance active", |v| {
            v.panels.get("power").is_some_and(|p| {
                p.rows.iter().any(|r| matches!(
                    r,
                    Row::Buttons(bs) if bs.iter().any(|b| b.id == "profile-performance" && b.background == Some(0x922b32))
                ))
            })
        })
        .await;
        let writes = test.profiles.lock().unwrap().writes.clone();
        assert_eq!(
            writes,
            vec!["power-saver".to_string(), "performance".to_string()]
        );

        // Unknown profiles are rejected with a visible notice.
        send(
            &commands,
            Command::new(Service::System, "profile", "nonexistent"),
        );
        wait_view(&mut updates, "unavailable notice", |v| {
            v.panels.get("power").is_some_and(|p| {
                p.rows
                    .iter()
                    .any(|r| matches!(r, Row::Text(t) if t.contains("unavailable")))
            })
        })
        .await;
        let writes = test.profiles.lock().unwrap().writes.clone();
        assert_eq!(writes.len(), 2);

        drop(commands);
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn profile_write_failure_is_visible() {
        let test = TestEnv::new();
        test.profiles.lock().unwrap().fail_write = true;
        let (commands, _settings, mut updates, handle) = start_engine(test.env.clone());
        wait_view(&mut updates, "profiles", |v| v.panels.contains_key("power")).await;
        send(
            &commands,
            Command::new(Service::System, "profile", "performance"),
        );
        wait_view(&mut updates, "profile failure notice", |v| {
            v.panels.get("power").is_some_and(|p| {
                p.rows
                    .iter()
                    .any(|r| matches!(r, Row::Text(t) if t.contains("Could not set power profile")))
            })
        })
        .await;
        assert_eq!(
            test.profiles.lock().unwrap().active.as_deref(),
            Some("balanced")
        );
        drop(commands);
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn profile_refresh_failure_clears_stale_state_and_recovers() {
        let mut test = TestEnv::new();
        test.env.timers.battery = Duration::from_millis(25);
        let (commands, _settings, mut updates, handle) = start_engine(test.env.clone());
        wait_view(&mut updates, "profile success", |v| {
            v.panels.get("power").is_some_and(|p| {
                p.rows.iter().any(|r| matches!(
                    r,
                    Row::Buttons(buttons) if buttons.iter().any(|b| b.id == "profile-balanced" && b.background == Some(0x216694))
                ))
            })
        })
        .await;

        test.profiles.lock().unwrap().fail_read = true;
        let failed = wait_view(&mut updates, "profile failure cleared", |v| {
            v.panels.get("power").is_some_and(|p| {
                p.rows.iter().any(|r| {
                    matches!(
                        r,
                        Row::Text(text) if text.contains("Power profiles unavailable")
                    )
                }) && p.rows.iter().any(|r| {
                    matches!(
                        r,
                        Row::Buttons(buttons)
                            if buttons.iter().any(|b| b.id == "profile-balanced")
                                && buttons
                                    .iter()
                                    .all(|b| same_action(&b.left, &Action::None))
                    )
                })
            }) && v
                .items
                .get("power")
                .is_some_and(|items| items[0].text.contains('\u{2014}'))
        })
        .await;
        assert!(panel_has_text(
            &failed.panels["power"],
            "Power profiles unavailable"
        ));

        test.profiles.lock().unwrap().fail_read = false;
        wait_view(&mut updates, "profile recovered", |v| {
            v.panels.get("power").is_some_and(|p| {
                !p.rows.iter().any(|r| matches!(
                    r,
                    Row::Text(text) if text.contains("Power profiles unavailable")
                )) && p.rows.iter().any(|r| matches!(
                    r,
                    Row::Buttons(buttons) if buttons.iter().any(|b| b.id == "profile-balanced" && b.background == Some(0x216694))
                ))
            }) && v
                .items
                .get("power")
                .is_some_and(|items| matches!(
                    items[0].icon.as_ref(),
                    Some(Icon::Name(name)) if name == "power-profile-balanced-symbolic"
                ))
        })
        .await;

        drop(commands);
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn session_actions_run_only_after_confirmation_command() {
        let test = TestEnv::new();
        let (commands, settings, mut updates, handle) = start_engine(test.env.clone());
        let view = wait_view(&mut updates, "initial", |v| v.panels.contains_key("power")).await;
        let power = &view.panels["power"];
        // No button in the power panel may execute a session action directly.
        let has_session_send = power.rows.iter().any(|row| match row {
            Row::Buttons(buttons) => buttons
                .iter()
                .any(|i| matches!(&i.left, Action::Send(cmd) if cmd.verb == "session")),
            _ => false,
        });
        assert!(!has_session_send);
        let session_buttons = power
            .rows
            .iter()
            .find_map(|row| match row {
                Row::Buttons(buttons)
                    if buttons.iter().any(|item| item.id.starts_with("session-")) =>
                {
                    Some(buttons)
                }
                _ => None,
            })
            .expect("session row");
        assert!(matches!(
            session_buttons
                .iter()
                .find(|i| i.id == "session-shutdown")
                .unwrap()
                .left,
            Action::Panel(ref id) if id == "confirm-shutdown"
        ));
        for action in SessionAction::ALL {
            let panel = &view.panels[&format!("confirm-{}", action.id())];
            let Row::Buttons(buttons) = &panel.rows[1] else {
                panic!("confirm buttons");
            };
            assert!(same_action(&buttons[0].left, &Action::Close));
            let Action::Send(command) = &buttons[1].left else {
                panic!("confirm send");
            };
            assert_eq!(command.service, Service::System);
            assert_eq!(command.verb, "session");
            assert_eq!(command.target, action.id());
        }
        assert!(test.session_actions.lock().unwrap().is_empty());

        settings
            .send(Settings {
                panel_epoch: 0,
                config: Arc::new(Config::default()),
                panel: Some("confirm-shutdown".to_string()),
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(test.session_actions.lock().unwrap().is_empty());

        send(
            &commands,
            Command::new(Service::System, "session", "shutdown"),
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        while test.session_actions.lock().unwrap().is_empty() {
            assert!(Instant::now() < deadline, "session command recorded");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let recorded = test.session_actions.lock().unwrap().clone();
        assert_eq!(recorded, vec![SessionAction::Shutdown]);
        send(&commands, Command::new(Service::System, "session", "bogus"));
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(test.session_actions.lock().unwrap().len(), 1);

        send(&commands, Command::new(Service::System, "resume", ""));
        wait_view(&mut updates, "resume view", |v| {
            v.items.contains_key("clock")
        })
        .await;
        drop(commands);
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
        let final_view = updates.borrow_and_update().clone();
        assert!(final_view.panels.contains_key("confirm-suspend"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failed_session_action_shows_error_on_active_confirmation() {
        let test = TestEnv::new();
        let actions = Arc::new(Mutex::new(Vec::new()));
        let mut env = test.env.clone();
        env.backend.session = SessionRunner::Recording {
            actions: actions.clone(),
            fail: true,
        };
        let (commands, settings, mut updates, handle) = start_engine(env);
        wait_view(&mut updates, "initial confirmation panels", |v| {
            v.panels.contains_key("confirm-shutdown")
        })
        .await;

        settings
            .send(Settings {
                panel_epoch: 1,
                config: Arc::new(Config::default()),
                panel: Some("confirm-shutdown".to_string()),
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;

        send(
            &commands,
            Command::new(Service::System, "session", "shutdown"),
        );
        let view = wait_view(&mut updates, "failure on confirm panel", |v| {
            v.panels.get("confirm-shutdown").is_some_and(|panel| {
                panel.rows.iter().any(
                    |row| matches!(row, Row::Text(text) if text.contains("Could not shut down")),
                )
            })
        })
        .await;
        assert_eq!(*actions.lock().unwrap(), vec![SessionAction::Shutdown]);
        assert!(view.panels.get("power").is_some_and(|panel| {
            panel
                .rows
                .iter()
                .all(|row| !matches!(row, Row::Text(text) if text.contains("Could not shut down")))
        }));

        drop(commands);
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn settings_change_preserves_state_and_updates_colors() {
        let test = TestEnv::new();
        let (commands, settings, mut updates, handle) = start_engine(test.env.clone());
        wait_view(&mut updates, "initial", |v| v.items.contains_key("clock")).await;

        send(
            &commands,
            Command::new(Service::System, "clock", "toggle-date"),
        );
        send(
            &commands,
            Command::new(Service::System, "battery", "toggle-time"),
        );
        wait_view(&mut updates, "toggled", |v| {
            v.items
                .get("clock")
                .is_some_and(|i| i[0].text.contains('-'))
                && v.items.get("power").is_some_and(|i| i[0].text == "1:30")
        })
        .await;

        let mut config = Config::default();
        config.colors.insert("clock".to_string(), 0x112233);
        config.colors.insert("brightness".to_string(), 0x445566);
        config
            .colors
            .insert("profile.balanced".to_string(), 0x778899);
        settings
            .send(settings_with(Arc::new(config), None))
            .unwrap();
        let view = wait_view(&mut updates, "recolored", |v| {
            v.items
                .get("clock")
                .is_some_and(|i| i[0].background == Some(0x112233))
                && v.items
                    .get("brightness")
                    .is_some_and(|i| i[0].background == Some(0x445566))
        })
        .await;
        assert_eq!(view.items["power"][0].background, Some(0x778899));
        // Toggle states and battery/profile data remain intact across reload.
        assert!(view.items["clock"][0].text.contains('-'));
        assert_eq!(view.items["power"][0].text, "1:30");
        assert!(view.panels["calendar"].rows == vec![Row::Calendar]);
        drop(commands);
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resume_refreshes_battery_brightness_and_clock_immediately() {
        let test = TestEnv::new();
        let (commands, _settings, mut updates, handle) = start_engine(test.env.clone());
        wait_view(&mut updates, "initial battery", |v| {
            v.items
                .get("power")
                .is_some_and(|items| items[0].text == "80")
        })
        .await;

        // Simulate changes that happened while suspended; periodic battery
        // interval is one hour so only resume can observe them promptly.
        fs::write(test.battery_dir.join("BAT0/capacity"), "55\n").unwrap();
        fs::write(test.battery_dir.join("BAT0/status"), "Charging\n").unwrap();
        fs::write(&test.backlight_file, "700\n").unwrap();
        fs::write(
            test.env
                .paths
                .backlight
                .join("intel_backlight/max_brightness"),
            "1000\n",
        )
        .unwrap();
        // Change CPU baseline and advance the counters.
        fs::write(
            &test.cpu_file,
            "cpu  1000 0 0 1000 0 0 0 0\ncpu0 500 0 0 500 0 0 0 0\ncpu1 500 0 0 500 0 0 0 0\n",
        )
        .unwrap();

        send(&commands, Command::new(Service::System, "resume", ""));
        let view = wait_view(&mut updates, "resumed state", |v| {
            v.items
                .get("power")
                .is_some_and(|items| items[0].text == "55")
                && v.items
                    .get("brightness")
                    .is_some_and(|items| items[0].text.starts_with("70"))
        })
        .await;
        assert_eq!(view.items["power"][0].indicator, Some(Indicator::On));
        assert_eq!(view.items["power"][0].foreground, Some(0xffffff));
        assert!(test.brightness_writes.lock().unwrap().is_empty());
        // CPU wasn't demanded (power panel closed), so resume left it idle.
        assert!(panel_heading_contains(
            &view.panels["power"],
            "CPU measuring"
        ));
        assert_eq!(
            row_cpu_grid(&view.panels["power"]),
            vec![(0, None), (1, None)]
        );

        drop(commands);
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cpu_sampling_only_while_power_panel_visible() {
        let test = TestEnv::new();
        let (commands, settings, mut updates, handle) = start_engine(test.env.clone());
        wait_view(&mut updates, "initial", |v| {
            v.items.contains_key("clock") && v.panels.contains_key("power")
        })
        .await;

        // Hidden power panel: no aggregate or detailed CPU timers even when
        // the power bar module is configured, and resume must not wake CPU.
        fs::write(
            &test.cpu_file,
            "cpu  110 0 0 110 0 0 0 0\ncpu0 55 0 0 55 0 0 0 0\ncpu1 55 0 0 55 0 0 0 0\n",
        )
        .unwrap();
        tokio::time::sleep(Duration::from_millis(70)).await;
        send(&commands, Command::new(Service::System, "resume", ""));
        tokio::time::sleep(Duration::from_millis(70)).await;
        let hidden = updates.borrow_and_update().clone();
        assert!(panel_heading_contains(
            &hidden.panels["power"],
            "CPU measuring"
        ));
        assert!(panel_has_text(
            &hidden.panels["power"],
            "Temperature: \u{2014}"
        ));
        assert!(panel_has_text(
            &hidden.panels["power"],
            "Load average: \u{2014}"
        ));
        assert_eq!(
            row_cpu_grid(&hidden.panels["power"]),
            vec![(0, None), (1, None)]
        );

        // Opening the power panel starts the single CPU sampler immediately.
        settings
            .send(settings_with(Arc::new(Config::default()), Some("power")))
            .unwrap();
        wait_view(&mut updates, "cpu baseline sample", |v| {
            v.panels.get("power").is_some_and(|p| {
                panel_has_text(p, "Temperature: 45")
                    && panel_has_text(p, "Load average: 0.42 / 0.31 / 0.25")
            })
        })
        .await;
        // Advance counters after the baseline so aggregate and per-core
        // utilization become measurable.
        fs::write(
            &test.cpu_file,
            "cpu  130 0 0 150 20 0 0 0\ncpu0 65 0 0 75 10 0 0 0\ncpu1 65 0 0 75 10 0 0 0\n",
        )
        .unwrap();
        let visible = wait_view(&mut updates, "cpu measured", |v| {
            v.panels.get("power").is_some_and(|p| {
                panel_heading_contains(p, "CPU 25% total")
                    && row_cpu_grid(p) == vec![(0, Some(25)), (1, Some(25))]
            })
        })
        .await;
        assert!(panel_heading_contains(
            &visible.panels["power"],
            "2 logical CPUs"
        ));
        assert!(!visible.panels.contains_key("cpu"));
        assert!(!visible.items.contains_key("cpu"));

        // Closing the power panel stops every CPU timer and clears state.
        settings
            .send(settings_with(Arc::new(Config::default()), None))
            .unwrap();
        wait_view(&mut updates, "cpu cleared", |v| {
            v.panels.get("power").is_some_and(|p| {
                panel_heading_contains(p, "CPU measuring")
                    && panel_has_text(p, "Temperature: \u{2014}")
                    && row_cpu_grid(p) == vec![(0, None), (1, None)]
            })
        })
        .await;
        fs::write(
            &test.cpu_file,
            "cpu  500 0 0 600 0 0 0 0\ncpu0 250 0 0 300 0 0 0 0\ncpu1 250 0 0 300 0 0 0 0\n",
        )
        .unwrap();
        tokio::time::sleep(Duration::from_millis(70)).await;
        let cleared = updates.borrow_and_update().clone();
        assert!(panel_heading_contains(
            &cleared.panels["power"],
            "CPU measuring"
        ));
        assert_eq!(
            row_cpu_grid(&cleared.panels["power"]),
            vec![(0, None), (1, None)]
        );

        drop(commands);
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn power_panel_keeps_core_grid_placeholders_through_open_and_reopen() {
        let test = TestEnv::new();
        let (commands, settings, mut updates, handle) = start_engine(test.env.clone());
        let initial = wait_view(&mut updates, "initial", |v| v.items.contains_key("clock")).await;
        assert_eq!(
            row_cpu_grid(&initial.panels["power"]),
            vec![(0, None), (1, None)]
        );

        settings
            .send(settings_with(Arc::new(Config::default()), Some("power")))
            .unwrap();
        let opened = wait_view(&mut updates, "open loading grid", |v| {
            v.panels.get("power").is_some_and(|p| {
                panel_heading_contains(p, "CPU measuring")
                    && panel_has_text(p, "Temperature: 45")
                    && panel_has_text(p, "Load average: 0.42 / 0.31 / 0.25")
                    && row_cpu_grid(p) == vec![(0, None), (1, None)]
            })
        })
        .await;
        let opened_row_count = opened.panels["power"].rows.len();
        // Unchanged counters must remain loading, never report fake 0% cells.
        tokio::time::sleep(Duration::from_millis(60)).await;
        let still_loading = updates.borrow_and_update().clone();
        assert!(panel_heading_contains(
            &still_loading.panels["power"],
            "CPU measuring"
        ));
        assert_eq!(
            row_cpu_grid(&still_loading.panels["power"]),
            vec![(0, None), (1, None)]
        );
        assert_eq!(still_loading.panels["power"].rows.len(), opened_row_count);

        fs::write(
            &test.cpu_file,
            "cpu  110 0 0 130 0 0 0 0\ncpu0 55 0 0 65 0 0 0 0\ncpu1 55 0 0 65 0 0 0 0\n",
        )
        .unwrap();
        let measured = wait_view(&mut updates, "measured grid", |v| {
            v.panels.get("power").is_some_and(|p| {
                panel_heading_contains(p, "CPU 25% total")
                    && row_cpu_grid(p) == vec![(0, Some(25)), (1, Some(25))]
            })
        })
        .await;
        assert_eq!(measured.panels["power"].rows.len(), opened_row_count);

        settings
            .send(settings_with(Arc::new(Config::default()), None))
            .unwrap();
        wait_view(&mut updates, "closed keeps cached grid", |v| {
            v.panels.get("power").is_some_and(|p| {
                panel_heading_contains(p, "CPU measuring")
                    && row_cpu_grid(p) == vec![(0, None), (1, None)]
            })
        })
        .await;

        // Hotplug while closed: reopening shows every new core as loading.
        fs::write(
            &test.cpu_file,
            "cpu  300 0 0 300 0 0 0 0\ncpu0 100 0 0 100 0 0 0 0\ncpu1 100 0 0 100 0 0 0 0\ncpu2 100 0 0 100 0 0 0 0\n",
        )
        .unwrap();
        settings
            .send(settings_with(Arc::new(Config::default()), Some("power")))
            .unwrap();
        wait_view(&mut updates, "reopened hotplug grid", |v| {
            v.panels.get("power").is_some_and(|p| {
                panel_heading_contains(p, "CPU measuring")
                    && panel_has_text(p, "Temperature: 45")
                    && row_cpu_grid(p) == vec![(0, None), (1, None), (2, None)]
            })
        })
        .await;
        fs::write(
            &test.cpu_file,
            "cpu  330 0 0 360 0 0 0 0\ncpu0 110 0 0 120 0 0 0 0\ncpu1 110 0 0 120 0 0 0 0\ncpu2 110 0 0 120 0 0 0 0\n",
        )
        .unwrap();
        wait_view(&mut updates, "measured hotplug grid", |v| {
            v.panels.get("power").is_some_and(|p| {
                panel_heading_contains(p, "CPU 33% total")
                    && row_cpu_grid(p) == vec![(0, Some(33)), (1, Some(33)), (2, Some(33))]
            })
        })
        .await;

        drop(commands);
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn main_dashboard_demands_brightness_and_power_without_cpu() {
        let test = TestEnv::new();
        fs::write(&test.backlight_file, "50\n").unwrap();
        let config = clock_only_config();
        let (commands, settings, mut updates, handle) =
            start_engine_with_settings(test.env.clone(), settings_with(config.clone(), None));
        wait_view(&mut updates, "clock only", |v| {
            v.items
                .get("clock")
                .is_some_and(|items| items[0].text.contains(':'))
        })
        .await;
        let initial = updates.borrow_and_update().clone();
        assert!(initial.items["brightness"][0].text.starts_with('\u{2014}'));
        assert_eq!(initial.items["power"][0].text, "\u{2014} \u{2014}");

        settings
            .send(settings_with(config.clone(), Some("main")))
            .unwrap();
        let view = wait_view(&mut updates, "main dashboard demand", |v| {
            v.items
                .get("brightness")
                .is_some_and(|items| items[0].text.starts_with("50"))
                && v.items
                    .get("power")
                    .is_some_and(|items| items[0].text == "80")
                && v.items.get("power").is_some_and(|items| {
                    matches!(
                        items[0].icon.as_ref(),
                        Some(Icon::Name(name)) if name == "power-profile-balanced-symbolic"
                    )
                })
        })
        .await;
        assert!(panel_heading_contains(
            &view.panels["power"],
            "CPU measuring"
        ));
        assert_eq!(
            row_cpu_grid(&view.panels["power"]),
            vec![(0, None), (1, None)]
        );

        // CPU remains gated off under the dashboard.
        fs::write(
            &test.cpu_file,
            "cpu  130 0 0 150 20 0 0 0\ncpu0 65 0 0 75 10 0 0 0\ncpu1 65 0 0 75 10 0 0 0\n",
        )
        .unwrap();
        tokio::time::sleep(Duration::from_millis(70)).await;
        let view = updates.borrow_and_update().clone();
        assert!(panel_heading_contains(
            &view.panels["power"],
            "CPU measuring"
        ));
        assert_eq!(
            row_cpu_grid(&view.panels["power"]),
            vec![(0, None), (1, None)]
        );

        settings.send(settings_with(config.clone(), None)).unwrap();
        wait_view(&mut updates, "main closed", |v| {
            v.items
                .get("brightness")
                .is_some_and(|items| items[0].text.starts_with('\u{2014}'))
                && v.items
                    .get("power")
                    .is_some_and(|items| items[0].text == "\u{2014} \u{2014}")
        })
        .await;
        drop(commands);
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn clock_only_right_list_gates_polls_and_reads() {
        let mut test = TestEnv::new();
        test.env.timers.battery = Duration::from_millis(20);
        fs::write(&test.backlight_file, "50\n").unwrap();
        let config = clock_only_config();
        let (commands, settings, mut updates, handle) =
            start_engine_with_settings(test.env.clone(), settings_with(config.clone(), None));

        let view = wait_view(&mut updates, "clock only view", |v| {
            v.items
                .get("clock")
                .is_some_and(|items| items[0].text.contains(':'))
        })
        .await;
        let assert_placeholders = |view: &View| {
            assert!(view.items["power"][0].text == "\u{2014} \u{2014}");
            assert!(view.items["brightness"][0].text.starts_with('\u{2014}'));
            let Row::Buttons(buttons) = &view.panels["power"].rows[1] else {
                panic!("profile row");
            };
            assert!(
                buttons
                    .iter()
                    .all(|button| same_action(&button.left, &Action::None))
            );
            assert!(panel_heading_contains(
                &view.panels["power"],
                "CPU measuring"
            ));
            assert!(row_cpu_grid(&view.panels["power"]).is_empty());
        };
        assert_placeholders(&view);

        // Change every backing source after the initial view; any active poll
        // would pick these up during the wait below.
        fs::write(&test.backlight_file, "80\n").unwrap();
        fs::write(test.battery_dir.join("BAT0/capacity"), "40\n").unwrap();
        fs::write(
            &test.cpu_file,
            "cpu  120 0 0 150 30 0 0 0\ncpu0 60 0 0 75 15 0 0 0\ncpu1 60 0 0 75 15 0 0 0\n",
        )
        .unwrap();

        // Let several CPU, brightness and periodic intervals pass.
        tokio::time::sleep(Duration::from_millis(90)).await;
        let view = updates.borrow_and_update().clone();
        assert_placeholders(&view);
        assert!(test.brightness_writes.lock().unwrap().is_empty());

        // Resume must not wake undemanded modules either.
        fs::write(&test.backlight_file, "90\n").unwrap();
        fs::write(test.battery_dir.join("BAT0/capacity"), "30\n").unwrap();
        send(&commands, Command::new(Service::System, "resume", ""));
        tokio::time::sleep(Duration::from_millis(60)).await;
        let view = updates.borrow_and_update().clone();
        assert_placeholders(&view);

        // Panel demand activates only that panel's reads.
        fs::write(&test.backlight_file, "50\n").unwrap();
        settings
            .send(settings_with(config.clone(), Some("brightness")))
            .unwrap();
        wait_view(&mut updates, "brightness panel demand", |v| {
            v.items
                .get("brightness")
                .is_some_and(|items| items[0].text.starts_with("50"))
        })
        .await;
        let view = updates.borrow_and_update().clone();
        assert!(view.items["power"][0].text == "\u{2014} \u{2014}");
        settings.send(settings_with(config.clone(), None)).unwrap();
        wait_view(&mut updates, "brightness panel closed", |v| {
            v.items
                .get("brightness")
                .is_some_and(|items| items[0].text.starts_with('\u{2014}'))
        })
        .await;

        fs::write(test.battery_dir.join("BAT0/capacity"), "80\n").unwrap();
        settings
            .send(settings_with(config.clone(), Some("power")))
            .unwrap();
        wait_view(&mut updates, "power baseline", |v| {
            v.items
                .get("power")
                .is_some_and(|items| items[0].text == "80")
                && v.panels.get("power").is_some_and(|p| {
                    panel_has_text(p, "Temperature: 45")
                        && panel_has_text(p, "Load average: 0.42 / 0.31 / 0.25")
                })
        })
        .await;
        fs::write(
            &test.cpu_file,
            "cpu  140 0 0 200 40 0 0 0\ncpu0 70 0 0 95 25 0 0 0\ncpu1 70 0 0 95 25 0 0 0\n",
        )
        .unwrap();
        wait_view(&mut updates, "power cpu grid", |v| {
            v.panels.get("power").is_some_and(|p| {
                panel_heading_contains(p, "CPU 25% total")
                    && row_cpu_grid(p) == vec![(0, Some(25)), (1, Some(25))]
            })
        })
        .await;
        let view = updates.borrow_and_update().clone();
        assert!(view.items["brightness"][0].text.starts_with('\u{2014}'));
        settings.send(settings_with(config.clone(), None)).unwrap();
        wait_view(&mut updates, "power panel closed", |v| {
            v.items
                .get("power")
                .is_some_and(|items| items[0].text == "\u{2014} \u{2014}")
                && v.panels.get("power").is_some_and(|p| {
                    panel_heading_contains(p, "CPU measuring")
                        && row_cpu_grid(p) == vec![(0, None), (1, None)]
                })
        })
        .await;
        assert!(test.brightness_writes.lock().unwrap().is_empty());

        drop(commands);
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn power_demand_follows_config_and_panel_visibility() {
        let test = TestEnv::new();
        let config_clock = clock_only_config();
        let config_power = power_config(&["clock"]);
        let (commands, settings, mut updates, handle) =
            start_engine_with_settings(test.env.clone(), settings_with(config_clock.clone(), None));
        wait_view(&mut updates, "clock only", |v| {
            v.items
                .get("clock")
                .is_some_and(|items| items[0].text.contains(':'))
        })
        .await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            updates.borrow_and_update().items["power"][0].text,
            "\u{2014} \u{2014}"
        );

        // Enabling the power module starts battery/profile data only, never CPU.
        settings
            .send(settings_with(config_power.clone(), None))
            .unwrap();
        wait_view(&mut updates, "power module active", |v| {
            v.items
                .get("power")
                .is_some_and(|items| items[0].text == "80")
                && v.items.get("power").is_some_and(|items| {
                    matches!(
                        items[0].icon.as_ref(),
                        Some(Icon::Name(name)) if name == "power-profile-balanced-symbolic"
                    )
                })
        })
        .await;
        fs::write(
            &test.cpu_file,
            "cpu  130 0 0 150 20 0 0 0\ncpu0 65 0 0 75 10 0 0 0\ncpu1 65 0 0 75 10 0 0 0\n",
        )
        .unwrap();
        tokio::time::sleep(Duration::from_millis(70)).await;
        let view = updates.borrow_and_update().clone();
        assert!(panel_heading_contains(
            &view.panels["power"],
            "CPU measuring"
        ));
        assert_eq!(
            row_cpu_grid(&view.panels["power"]),
            vec![(0, None), (1, None)]
        );

        // Disabling the module clears battery/profile state.
        settings
            .send(settings_with(config_clock.clone(), None))
            .unwrap();
        wait_view(&mut updates, "power module disabled", |v| {
            v.items
                .get("power")
                .is_some_and(|items| items[0].text == "\u{2014} \u{2014}")
        })
        .await;

        // Panel visibility starts CPU sampling even when the module is disabled.
        settings
            .send(settings_with(config_clock.clone(), Some("power")))
            .unwrap();
        wait_view(&mut updates, "power panel cpu", |v| {
            v.panels.get("power").is_some_and(|p| {
                panel_has_text(p, "Temperature: 45")
                    && panel_has_text(p, "Load average: 0.42 / 0.31 / 0.25")
            })
        })
        .await;
        let view = updates.borrow_and_update().clone();
        assert!(panel_heading_contains(
            &view.panels["power"],
            "CPU measuring"
        ));
        // Baseline was read from the changed file; advance it once more so the
        // next sample measures utilization.
        fs::write(
            &test.cpu_file,
            "cpu  140 0 10 220 30 0 0 0\ncpu0 72 0 3 100 25 0 0 0\ncpu1 72 0 3 100 25 0 0 0\n",
        )
        .unwrap();
        wait_view(&mut updates, "power panel grid", |v| {
            v.panels.get("power").is_some_and(|p| {
                panel_heading_contains(p, "CPU 20% total")
                    && row_cpu_grid(p) == vec![(0, Some(20)), (1, Some(20))]
            })
        })
        .await;

        // Closing the panel stops CPU sampling and clears its state.
        settings.send(settings_with(config_clock, None)).unwrap();
        wait_view(&mut updates, "power panel closed", |v| {
            v.panels.get("power").is_some_and(|p| {
                panel_heading_contains(p, "CPU measuring")
                    && row_cpu_grid(p) == vec![(0, None), (1, None)]
                    && panel_has_text(p, "Temperature: \u{2014}")
            })
        })
        .await;

        drop(commands);
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn aborting_engine_future_cancels_scoped_bus_task() {
        let test = TestEnv::new();
        let (settings_tx, settings_rx) = watch::channel(Settings::default());
        let (updates_tx, _updates_rx) = watch::channel(Arc::new(View::default()));
        let (commands_tx, commands_rx) = mpsc::channel(8);
        let ctx = Context {
            settings: settings_rx,
            updates: updates_tx,
            commands: commands_rx,
        };
        let (event_tx, event_rx) = mpsc::channel::<BusEvent>(8);
        let event_keep = event_tx.clone();

        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = cancelled.clone();
        let task = AbortOnDrop::new(tokio::spawn(async move {
            let _flag = DropFlag(flag);
            std::future::pending::<()>().await;
        }));

        let engine = tokio::spawn(run_engine_loop(
            ctx,
            test.env.clone(),
            None,
            event_rx,
            event_keep,
            Some(task),
        ));
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!cancelled.load(Ordering::SeqCst));

        engine.abort();
        let _ = engine.await;
        let deadline = Instant::now() + Duration::from_secs(2);
        while !cancelled.load(Ordering::SeqCst) {
            assert!(
                Instant::now() < deadline,
                "bus task was not aborted when the engine future was dropped"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        drop(commands_tx);
        drop(settings_tx);
        drop(event_tx);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn closed_command_channel_exits_even_without_events() {
        let test = TestEnv::new();
        let (commands, _settings, _updates, handle) = start_engine(test.env.clone());
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(commands);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("engine exits when command channel closes")
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn missing_hardware_still_publishes_full_view() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let env = EngineEnv {
            paths: Paths {
                cpu_stat: root.join("missing-stat"),
                cpu_loadavg: root.join("missing-loadavg"),
                hwmon: root.join("missing-hwmon"),
                backlight: root.join("missing-backlight"),
                power_supply: root.join("missing-power"),
            },
            timers: Timers {
                cpu: Duration::from_millis(20),
                brightness: Duration::from_millis(1000),
                brightness_absent: Duration::from_millis(1000),
                battery: Duration::from_secs(3600),
            },
            backend: Backend {
                brightness: BrightnessWriter::Recording {
                    writes: Arc::new(Mutex::new(Vec::new())),
                    fail: Arc::new(Mutex::new(false)),
                },
                profiles: ProfileBackend::Memory(Arc::new(Mutex::new(MemoryProfiles {
                    fail_read: true,
                    ..MemoryProfiles::default()
                }))),
                session: SessionRunner::Recording {
                    actions: Arc::new(Mutex::new(Vec::new())),
                    fail: false,
                },
            },
            use_bus: false,
        };
        let (commands, settings, mut updates, handle) = start_engine(env);
        let view = wait_view(&mut updates, "full view", |v| {
            v.items.len() == 3 && v.panels.contains_key("power")
        })
        .await;
        assert!(!view.panels.contains_key("cpu"));
        assert_eq!(view.items["power"][0].text, "\u{2014} \u{2014}");
        assert!(view.items["brightness"][0].text.starts_with('\u{2014}'));
        assert!(view.items["power"][0].detail.contains("No battery"));
        assert!(view.panels["brightness"].title == "Brightness");
        assert!(panel_has_text(&view.panels["power"], "unavailable"));
        assert!(row_cpu_grid(&view.panels["power"]).is_empty());

        // Opening the power panel with missing CPU stats keeps every row and
        // never invents placeholder cores.
        settings
            .send(settings_with(Arc::new(Config::default()), Some("power")))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        let opened = updates.borrow_and_update().clone();
        let power = &opened.panels["power"];
        assert!(panel_heading_contains(power, "CPU measuring"));
        assert!(panel_has_text(power, "Temperature: \u{2014}"));
        assert!(panel_has_text(power, "Load average: \u{2014}"));
        assert!(row_cpu_grid(power).is_empty());
        assert_eq!(power.rows.len(), view.panels["power"].rows.len());
        drop(commands);
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn brightness_failure_is_shown_and_no_device_ignores_gesture() {
        let test = TestEnv::new();
        let mut env = test.env.clone();
        env.backend.brightness = BrightnessWriter::Recording {
            writes: Arc::new(Mutex::new(Vec::new())),
            fail: Arc::new(Mutex::new(true)),
        };
        let (commands, _settings, mut updates, handle) = start_engine(env);
        wait_view(&mut updates, "initial", |v| {
            v.items.contains_key("brightness")
        })
        .await;
        send(
            &commands,
            Command::new(Service::System, "brightness", "step").value(20),
        );
        wait_view(&mut updates, "brightness error", |v| {
            v.panels.get("brightness").is_some_and(|p| {
                p.rows
                    .iter()
                    .any(|r| matches!(r, Row::Text(t) if t.contains("Could not set brightness")))
            })
        })
        .await;
        drop(commands);
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dashboard_shows_brightness_failure_notice_and_clears_after_retry() {
        let test = TestEnv::new();
        fs::write(&test.backlight_file, "50\n").unwrap();
        *test.brightness_fail.lock().unwrap() = true;
        let (commands, _settings, mut updates, handle) = start_engine(test.env.clone());
        wait_view(&mut updates, "initial brightness", |v| {
            v.items
                .get("brightness")
                .is_some_and(|items| items[0].text.starts_with("50"))
        })
        .await;

        send(
            &commands,
            Command::new(Service::System, "brightness", "step").value(20),
        );
        let failed = wait_view(&mut updates, "brightness write failure", |v| {
            v.panels.get("brightness").is_some_and(|panel| {
                panel.rows.iter().any(|row| {
                    matches!(row, Row::Text(text) if text.contains("Could not set brightness"))
                })
            })
        })
        .await;

        let mut snapshot = crate::model::Snapshot::default();
        snapshot.views.insert(Service::System, failed.clone());
        let main = crate::dashboard::build(&snapshot);
        let notice = main
            .rows
            .iter()
            .position(
                |row| matches!(row, Row::Text(text) if text.contains("Could not set brightness")),
            )
            .expect("brightness failure notice on dashboard");
        let controls = main
            .rows
            .iter()
            .position(|row| {
                matches!(row, Row::Buttons(items) if items
                    .iter()
                    .any(|item| item.id == "brightness-down" || item.id == "brightness-up"))
            })
            .expect("brightness controls row on dashboard");
        assert!(notice > controls);

        // A successful retry clears the notice from the built view and dashboard.
        *test.brightness_fail.lock().unwrap() = false;
        send(
            &commands,
            Command::new(Service::System, "brightness", "step").value(20),
        );
        let recovered = wait_view(&mut updates, "brightness retry cleared", |v| {
            v.panels.get("brightness").is_some_and(|panel| {
                panel.rows.iter().all(|row| {
                    !matches!(row, Row::Text(text) if text.contains("Could not set brightness"))
                })
            })
        })
        .await;
        snapshot.views.insert(Service::System, recovered);
        let main = crate::dashboard::build(&snapshot);
        assert!(main.rows.iter().all(|row| {
            !matches!(row, Row::Text(text) if text.contains("Could not set brightness"))
        }));

        drop(commands);
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    }

    #[test]
    fn clock_panel_and_window_dates_across_year_boundary() {
        let mut state = base_state();
        state.show_date = true;
        let dec = local_time(2026, 12, 31, 23, 59);
        let jan = local_time(2027, 1, 1, 0, 0);
        let v_dec = build_view(&state, dec);
        let v_jan = build_view(&state, jan);
        assert_eq!(v_dec.items["clock"][0].text, "2026-12-31");
        assert_eq!(v_jan.items["clock"][0].text, "2027-01-01");
        assert!(v_jan.items["clock"][0].tooltip.contains("2027"));
    }
}
