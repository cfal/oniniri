//! PipeWire/PulseAudio adapter built on bounded, argv-only `pactl` calls and
//! a long-lived `pactl subscribe` child for change notifications.

use serde_json::Value;
use std::{
    collections::{BTreeMap, VecDeque},
    path::PathBuf,
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
    sync::{mpsc, watch},
    time::Instant,
};

pub(crate) const COMMAND_TIMEOUT: Duration = Duration::from_millis(1500);
pub(crate) const VOLUME_DEBOUNCE: Duration = Duration::from_millis(70);
pub(crate) const REFRESH_DEBOUNCE: Duration = Duration::from_millis(40);
const SUBSCRIBE_BACKOFF_MIN: Duration = Duration::from_millis(150);
const SUBSCRIBE_BACKOFF_MAX: Duration = Duration::from_secs(5);
const SUBSCRIBE_STABLE_AFTER: Duration = Duration::from_millis(250);
const SUBSCRIBE_HEALTHY_RUN: Duration = Duration::from_secs(2);
const READ_RETRY_BACKOFF_MIN: Duration = Duration::from_millis(150);
const READ_RETRY_BACKOFF_MAX: Duration = Duration::from_secs(5);

const MAX_OUTPUT_BYTES: usize = 1024 * 1024;
const MAX_ERROR_BYTES: usize = 8 * 1024;
const MAX_DEVICES: usize = 64;
const MAX_CARDS: usize = 16;
const MAX_PROFILES: usize = 24;
const MAX_SUB_LINE_BYTES: usize = 2048;
const MAX_ERROR_CHARS: usize = 140;
const SUB_QUEUE_CAPACITY: usize = 16;
pub(crate) const BACKEND_QUEUE_CAPACITY: usize = 64;

#[derive(Clone, Debug)]
pub(crate) struct AudioOptions {
    pub(crate) program: String,
    pub(crate) home: Option<PathBuf>,
}

impl AudioOptions {
    pub(crate) fn from_env() -> Self {
        Self {
            program: "pactl".to_owned(),
            home: std::env::var_os("HOME").map(PathBuf::from),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ChannelKind {
    Output,
    Input,
}

impl ChannelKind {
    pub(super) fn maximum(self) -> i32 {
        match self {
            Self::Output => super::MAX_OUTPUT_VOLUME,
            Self::Input => 100,
        }
    }

    fn verb_prefix(self) -> &'static str {
        match self {
            Self::Output => "sink",
            Self::Input => "source",
        }
    }

    pub(crate) fn target_name(self) -> &'static str {
        match self {
            Self::Output => "sink",
            Self::Input => "source",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Device {
    pub(crate) name: String,
    pub(crate) label: String,
    pub(crate) description: String,
    pub(crate) volume: i32,
    // A local control limit for this device, independent of its server level.
    pub(super) volume_limit: i32,
    pub(crate) muted: bool,
    pub(crate) available: bool,
    pub(crate) is_default: bool,
    pub(crate) bluetooth: bool,
    pub(crate) channel: ChannelKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BtProfile {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) available: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BtCard {
    pub(crate) name: String,
    pub(crate) label: String,
    pub(crate) active_profile: Option<String>,
    pub(crate) profiles: Vec<BtProfile>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct AudioState {
    pub(crate) outputs: Vec<Device>,
    pub(crate) inputs: Vec<Device>,
    pub(crate) cards: Vec<BtCard>,
}

impl AudioState {
    pub(crate) fn default_output(&self) -> Option<&Device> {
        self.outputs.iter().find(|d| d.is_default)
    }

    pub(crate) fn default_input(&self) -> Option<&Device> {
        self.inputs.iter().find(|d| d.is_default)
    }

    pub(crate) fn default_device(&self, channel: ChannelKind) -> Option<&Device> {
        match channel {
            ChannelKind::Output => self.default_output(),
            ChannelKind::Input => self.default_input(),
        }
    }

    pub(crate) fn device(&self, channel: ChannelKind, name: &str) -> Option<&Device> {
        match channel {
            ChannelKind::Output => self.outputs.iter().find(|d| d.name == name),
            ChannelKind::Input => self.inputs.iter().find(|d| d.name == name),
        }
    }

    pub(crate) fn device_mut(&mut self, channel: ChannelKind, name: &str) -> Option<&mut Device> {
        match channel {
            ChannelKind::Output => self.outputs.iter_mut().find(|d| d.name == name),
            ChannelKind::Input => self.inputs.iter_mut().find(|d| d.name == name),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct VolumeTarget {
    pub(crate) channel: ChannelKind,
    pub(crate) device: String,
}

impl VolumeTarget {
    fn limit(&self, state: &Option<AudioState>) -> i32 {
        state
            .as_ref()
            .and_then(|s| s.device(self.channel, &self.device))
            .map_or(100, |d| d.volume_limit)
            .min(self.channel.maximum())
    }

    fn for_default(state: &AudioState, channel: ChannelKind) -> Option<Self> {
        state.default_device(channel).map(|device| Self {
            channel,
            device: device.name.clone(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WriteOp {
    SetVolume {
        channel: ChannelKind,
        value: i32,
        device: Option<String>,
    },
    Adjust {
        channel: ChannelKind,
        delta: i32,
        device: Option<String>,
    },
    ToggleMute {
        channel: ChannelKind,
        device: Option<String>,
    },
    SetMute {
        channel: ChannelKind,
        muted: bool,
        device: Option<String>,
    },
    SetDefault {
        channel: ChannelKind,
        device: String,
    },
    SetProfile {
        card: String,
        profile: String,
    },
    OpenSettings,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BackendCmd {
    Write(WriteOp),
    OutputLimit { device: String, percent: i32 },
    Resume,
    Refresh,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct BackendSnapshot {
    pub(crate) state: Option<AudioState>,
    pub(crate) error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SubMsg {
    Event,
    Up,
    Down,
}

struct TaskGuard(tokio::task::JoinHandle<()>);

impl Drop for TaskGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(crate) fn volume_percent_from_pactl(raw: u64) -> i32 {
    let percent = raw.saturating_mul(100).saturating_add(32768) / 65536;
    percent.min(ChannelKind::Output.maximum() as u64) as i32
}

pub(crate) fn parse_info(text: &str) -> Result<(Option<String>, Option<String>), String> {
    let trimmed = text.trim();
    if trimmed.starts_with('{') {
        let value: Value =
            serde_json::from_str(trimmed).map_err(|_| "invalid pactl info output".to_owned())?;
        let object = value
            .as_object()
            .ok_or_else(|| "invalid pactl info output".to_owned())?;
        let field = |key: &str| {
            object
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        return Ok((field("default_sink_name"), field("default_source_name")));
    }

    let mut sink = None;
    let mut source = None;
    let mut recognized = false;
    for line in text.lines() {
        if let Some((key, value)) = line.split_once(':') {
            let value = value.trim();
            let value = (!value.is_empty()).then(|| value.to_owned());
            match key.trim() {
                "Default Sink" => {
                    recognized = true;
                    sink = value;
                }
                "Default Source" => {
                    recognized = true;
                    source = value;
                }
                _ => {}
            }
        }
    }
    if recognized {
        Ok((sink, source))
    } else {
        Err("invalid pactl info output".to_owned())
    }
}

fn props(item: &Value) -> Option<&serde_json::Map<String, Value>> {
    item.get("properties").and_then(Value::as_object)
}

fn prop<'a>(item: &'a Value, key: &str) -> Option<&'a str> {
    props(item)
        .and_then(|p| p.get(key))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn is_bluetooth_device(item: &Value, name: &str) -> bool {
    name.starts_with("bluez_")
        || prop(item, "device.api") == Some("bluez")
        || prop(item, "device.bus") == Some("bluetooth")
}

fn device_label(item: &Value, name: &str) -> String {
    prop(item, "node.nick")
        .or_else(|| prop(item, "device.description"))
        .or_else(|| {
            item.get("description")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or(name)
        .to_owned()
}

fn ports_available(item: &Value) -> bool {
    let Some(ports) = item.get("ports").and_then(Value::as_array) else {
        return true;
    };
    if ports.is_empty() {
        return true;
    }
    ports
        .iter()
        .any(|port| port.get("availability").and_then(Value::as_str) != Some("not available"))
}

fn is_monitor_source(item: &Value, name: &str) -> bool {
    name.ends_with(".monitor")
        || prop(item, "device.class") == Some("monitor")
        || item.get("monitor_of_sink").is_some_and(|v| !v.is_null())
}

fn cap_devices(devices: &mut Vec<Device>) {
    if devices.len() <= MAX_DEVICES {
        return;
    }
    let default = devices.iter().find(|d| d.is_default).cloned();
    devices.truncate(MAX_DEVICES);
    if let Some(default) = default
        && !devices.iter().any(|d| d.name == default.name)
        && let Some(last) = devices.last_mut()
    {
        *last = default;
    }
}

pub(crate) fn parse_devices_json(
    text: &str,
    channel: ChannelKind,
    default_name: Option<&str>,
) -> Result<Vec<Device>, String> {
    let value: Value =
        serde_json::from_str(text).map_err(|_| "invalid pactl device list".to_owned())?;
    let items = value
        .as_array()
        .ok_or_else(|| "invalid pactl device list".to_owned())?;
    let default_name = default_name.map(str::trim).filter(|s| !s.is_empty());
    let mut devices = Vec::new();
    for item in items {
        let Some(name) = item.get("name").and_then(Value::as_str) else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        if channel == ChannelKind::Input && is_monitor_source(item, name) {
            continue;
        }
        let volume = item
            .get("volume")
            .and_then(Value::as_object)
            .and_then(|channels| {
                channels
                    .values()
                    .filter_map(|channel| channel.get("value").and_then(Value::as_u64))
                    .max()
            })
            .unwrap_or(0);
        let description = item
            .get("description")
            .and_then(Value::as_str)
            .or_else(|| prop(item, "device.description"))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| device_label(item, name));
        devices.push(Device {
            name: name.to_owned(),
            label: device_label(item, name),
            description,
            volume: volume_percent_from_pactl(volume).min(channel.maximum()),
            volume_limit: 100,
            muted: item.get("mute").and_then(Value::as_bool).unwrap_or(false),
            available: ports_available(item),
            is_default: default_name == Some(name),
            bluetooth: is_bluetooth_device(item, name),
            channel,
        });
    }
    cap_devices(&mut devices);
    Ok(devices)
}

pub(crate) fn parse_cards_json(text: &str) -> Result<Vec<BtCard>, String> {
    let value: Value =
        serde_json::from_str(text).map_err(|_| "invalid pactl card list".to_owned())?;
    let items = value
        .as_array()
        .ok_or_else(|| "invalid pactl card list".to_owned())?;
    let mut cards = Vec::new();
    for item in items {
        let Some(name) = item.get("name").and_then(Value::as_str) else {
            continue;
        };
        if name.is_empty() || !is_bluetooth_device(item, name) {
            continue;
        }
        let label = prop(item, "device.description")
            .or_else(|| prop(item, "device.alias"))
            .or_else(|| prop(item, "device.string"))
            .map(str::to_owned)
            .unwrap_or_else(|| name.to_owned());
        let mut profiles = Vec::new();
        if let Some(map) = item.get("profiles").and_then(Value::as_object) {
            for (profile_name, profile) in map {
                profiles.push(BtProfile {
                    name: profile_name.clone(),
                    description: profile
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(profile_name)
                        .to_owned(),
                    available: profile
                        .get("available")
                        .and_then(Value::as_bool)
                        .unwrap_or(true),
                });
            }
        }
        profiles.sort_by(|a, b| a.name.cmp(&b.name));
        profiles.truncate(MAX_PROFILES);
        let active_profile = match item.get("active_profile") {
            Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
            Some(Value::Object(map)) => map
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            _ => item
                .get("active_profile_name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        };
        cards.push(BtCard {
            name: name.to_owned(),
            label,
            active_profile,
            profiles,
        });
        if cards.len() >= MAX_CARDS {
            break;
        }
    }
    Ok(cards)
}

pub(crate) fn is_relevant_subscription_event(line: &str) -> bool {
    let Some(rest) = line.trim().strip_prefix("Event '") else {
        return false;
    };
    let Some((_, after)) = rest.split_once("' on ") else {
        return false;
    };
    let target = after.split_whitespace().next().unwrap_or_default();
    matches!(target, "sink" | "source" | "card" | "server")
}

fn command_label(args: &[&str]) -> String {
    let mut iter = args.iter().copied().skip_while(|arg| arg.starts_with('-'));
    let Some(first) = iter.next() else {
        return "pactl".to_owned();
    };
    if first == "list"
        && let Some(kind) = iter.next()
    {
        return format!("pactl list {kind}");
    }
    format!("pactl {first}")
}

fn short_error(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let line = text.lines().map(str::trim).find(|line| !line.is_empty());
    let Some(line) = line else {
        return String::new();
    };
    line.chars()
        .filter(|c| !c.is_control())
        .take(MAX_ERROR_CHARS)
        .collect()
}

async fn read_capped<R: AsyncRead + Unpin>(
    reader: Option<R>,
    cap: usize,
) -> Result<Vec<u8>, String> {
    let Some(mut reader) = reader else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = reader
            .read(&mut buf)
            .await
            .map_err(|e| format!("audio command read failed: {}", e.kind()))?;
        if n == 0 {
            break;
        }
        if out.len() < cap {
            let take = (cap - out.len()).min(n);
            out.extend_from_slice(&buf[..take]);
        }
    }
    Ok(out)
}

pub(crate) async fn run_pactl(options: &AudioOptions, args: &[&str]) -> Result<String, String> {
    let label = command_label(args);
    let mut child = Command::new(&options.program)
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("could not start {}: {}", options.program, e.kind()))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let fut = async move {
        let mut child = child;
        let out_fut = read_capped(stdout, MAX_OUTPUT_BYTES);
        let err_fut = read_capped(stderr, MAX_ERROR_BYTES);
        let wait_fut = async {
            child
                .wait()
                .await
                .map_err(|e| format!("audio command wait failed: {}", e.kind()))
        };
        let (out, err, status) = tokio::try_join!(out_fut, err_fut, wait_fut)?;
        Ok::<_, String>((out, err, status))
    };
    let (out, err, status) = match tokio::time::timeout(COMMAND_TIMEOUT, fut).await {
        Ok(Ok(value)) => value,
        Ok(Err(err)) => return Err(err),
        Err(_) => return Err(format!("{label} timed out")),
    };
    if !status.success() {
        let detail = short_error(&err);
        return Err(match (status.code(), detail.is_empty()) {
            (Some(code), true) => format!("{label} failed ({code})"),
            (Some(code), false) => format!("{label} failed ({code}): {detail}"),
            (None, true) => format!("{label} failed"),
            (None, false) => format!("{label} failed: {detail}"),
        });
    }
    String::from_utf8(out).map_err(|_| format!("{label} returned invalid UTF-8"))
}

async fn read_audio_state(options: &AudioOptions) -> Result<AudioState, String> {
    let (info, sinks, sources, cards) = tokio::join!(
        run_pactl(options, &["--format=json", "info"]),
        run_pactl(options, &["--format=json", "list", "sinks"]),
        run_pactl(options, &["--format=json", "list", "sources"]),
        run_pactl(options, &["--format=json", "list", "cards"]),
    );
    let (default_sink, default_source) = parse_info(&info?)?;
    let outputs = parse_devices_json(&sinks?, ChannelKind::Output, default_sink.as_deref())?;
    let inputs = parse_devices_json(&sources?, ChannelKind::Input, default_source.as_deref())?;
    let cards = parse_cards_json(&cards?)?;
    Ok(AudioState {
        outputs,
        inputs,
        cards,
    })
}

async fn spawn_detached(mut command: Command) -> Result<(), String> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = command
        .spawn()
        .map_err(|e| format!("could not launch sound settings: {}", e.kind()))?;
    tokio::spawn(async move {
        let _ = child.wait().await;
    });
    Ok(())
}

pub(crate) async fn open_sound_settings(options: &AudioOptions) -> Result<(), String> {
    if let Some(home) = &options.home {
        let script = home.join(".config/waybar/open-sound-settings.sh");
        if tokio::fs::try_exists(&script).await.unwrap_or(false) {
            let command = Command::new(&script);
            if spawn_detached(command).await.is_ok() {
                return Ok(());
            }
        }
    }
    let mut command = Command::new("gnome-control-center");
    command.arg("sound").env("XDG_CURRENT_DESKTOP", "GNOME");
    spawn_detached(command).await
}

fn force_refresh(deadline: &mut Option<Instant>) {
    *deadline = Some(Instant::now());
}

fn schedule_deadline_min(deadline: &mut Option<Instant>, at: Instant) {
    *deadline = Some(match *deadline {
        Some(existing) => existing.min(at),
        None => at,
    });
}

fn throttle_refresh(deadline: &mut Option<Instant>) {
    schedule_deadline_min(deadline, Instant::now() + REFRESH_DEBOUNCE);
}

fn queue_volume(
    state: &Option<AudioState>,
    pending: &mut BTreeMap<VolumeTarget, i32>,
    overrides: &mut BTreeMap<VolumeTarget, i32>,
    deadline: &mut Option<Instant>,
    target: VolumeTarget,
    value: i32,
) {
    let value = value.clamp(0, target.limit(state));
    pending.insert(target.clone(), value);
    overrides.insert(target, value);
    if deadline.is_none() {
        *deadline = Some(Instant::now() + VOLUME_DEBOUNCE);
    }
}

fn valid_device_name(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('-') && !name.chars().any(|c| c == '\0' || c.is_control())
}

fn resolve_volume_target(
    raw_state: &Option<AudioState>,
    channel: ChannelKind,
    device: Option<&str>,
) -> Option<VolumeTarget> {
    match device {
        Some(name) if valid_device_name(name) => Some(VolumeTarget {
            channel,
            device: name.to_owned(),
        }),
        Some(_) => None,
        None => raw_state
            .as_ref()
            .and_then(|state| VolumeTarget::for_default(state, channel)),
    }
}

fn device_present(raw_state: &Option<AudioState>, target: &VolumeTarget) -> bool {
    raw_state
        .as_ref()
        .and_then(|state| state.device(target.channel, &target.device))
        .is_some()
}

enum ImmediateCheck {
    Device(VolumeTarget),
    Profile { card: String, profile: String },
}

fn immediate_check(op: &WriteOp) -> Option<ImmediateCheck> {
    match op {
        WriteOp::ToggleMute {
            channel,
            device: Some(device),
        }
        | WriteOp::SetMute {
            channel,
            device: Some(device),
            ..
        } => Some(ImmediateCheck::Device(VolumeTarget {
            channel: *channel,
            device: device.clone(),
        })),
        WriteOp::ToggleMute { device: None, .. } | WriteOp::SetMute { device: None, .. } => {
            Some(ImmediateCheck::Device(VolumeTarget {
                channel: ChannelKind::Output,
                device: String::new(),
            }))
        }
        WriteOp::SetDefault { channel, device } => Some(ImmediateCheck::Device(VolumeTarget {
            channel: *channel,
            device: device.clone(),
        })),
        WriteOp::SetProfile { card, profile } => Some(ImmediateCheck::Profile {
            card: card.clone(),
            profile: profile.clone(),
        }),
        WriteOp::SetVolume { .. } | WriteOp::Adjust { .. } | WriteOp::OpenSettings => None,
    }
}

fn immediate_check_present(raw_state: &Option<AudioState>, check: &ImmediateCheck) -> bool {
    match check {
        ImmediateCheck::Device(target) => device_present(raw_state, target),
        ImmediateCheck::Profile { card, profile } => raw_state.as_ref().is_some_and(|state| {
            state.cards.iter().any(|item| {
                item.name == *card && item.profiles.iter().any(|entry| entry.name == *profile)
            })
        }),
    }
}

fn is_route_change(op: &WriteOp) -> bool {
    matches!(op, WriteOp::SetDefault { .. } | WriteOp::SetProfile { .. })
}

async fn write_volume(
    options: &AudioOptions,
    target: &VolumeTarget,
    value: i32,
) -> Result<(), String> {
    let verb = format!("set-{}-volume", target.channel.verb_prefix());
    let percent = format!("{}%", value.clamp(0, target.channel.maximum()));
    run_pactl(
        options,
        &[verb.as_str(), target.device.as_str(), percent.as_str()],
    )
    .await
    .map(|_| ())
}

#[allow(clippy::too_many_arguments)]
async fn flush_pending_volumes(
    options: &AudioOptions,
    raw_state: &Option<AudioState>,
    pending: &mut BTreeMap<VolumeTarget, i32>,
    overrides: &mut BTreeMap<VolumeTarget, i32>,
    write_error: &mut Option<String>,
    refresh_deadline: &mut Option<Instant>,
    clear_write_on_refresh: &mut bool,
) {
    let writes: Vec<(VolumeTarget, i32)> = std::mem::take(pending).into_iter().collect();
    if writes.is_empty() {
        return;
    }
    let mut last_error = None;
    for (target, value) in writes {
        if !device_present(raw_state, &target) {
            overrides.remove(&target);
            last_error = Some("Audio device is no longer available".to_owned());
            continue;
        }
        if let Err(err) = write_volume(options, &target, value.min(target.limit(raw_state))).await {
            overrides.remove(&target);
            last_error = Some(err);
        }
    }
    if last_error.is_some() {
        *write_error = last_error;
        *clear_write_on_refresh = false;
    } else {
        *write_error = None;
    }
    throttle_refresh(refresh_deadline);
}

async fn execute_immediate_write(options: &AudioOptions, op: WriteOp) -> Result<(), String> {
    match op {
        WriteOp::ToggleMute { channel, device } => {
            let device = device.ok_or_else(|| "Audio device is no longer available".to_owned())?;
            let verb = format!("set-{}-mute", channel.verb_prefix());
            run_pactl(options, &[verb.as_str(), device.as_str(), "toggle"])
                .await
                .map(|_| ())
        }
        WriteOp::SetMute {
            channel,
            muted,
            device,
        } => {
            let device = device.ok_or_else(|| "Audio device is no longer available".to_owned())?;
            let verb = format!("set-{}-mute", channel.verb_prefix());
            let value = if muted { "1" } else { "0" };
            run_pactl(options, &[verb.as_str(), device.as_str(), value])
                .await
                .map(|_| ())
        }
        WriteOp::SetDefault { channel, device } => {
            let verb = format!("set-default-{}", channel.verb_prefix());
            run_pactl(options, &[verb.as_str(), device.as_str()])
                .await
                .map(|_| ())
        }
        WriteOp::SetProfile { card, profile } => run_pactl(
            options,
            &["set-card-profile", card.as_str(), profile.as_str()],
        )
        .await
        .map(|_| ()),
        WriteOp::SetVolume { .. } | WriteOp::Adjust { .. } | WriteOp::OpenSettings => Ok(()),
    }
}

#[allow(clippy::too_many_arguments)]
async fn refresh_and_confirm(
    options: &AudioOptions,
    raw_state: &mut Option<AudioState>,
    read_error: &mut Option<String>,
    write_error: &mut Option<String>,
    clear_write_error: bool,
    overrides: &mut BTreeMap<VolumeTarget, i32>,
    pending: &BTreeMap<VolumeTarget, i32>,
    refresh_deadline: &mut Option<Instant>,
    read_retry_backoff: &mut Duration,
) -> bool {
    match read_audio_state(options).await {
        Ok(mut state) => {
            // Keep an opt-in boost through refreshes for the same connected
            // sink. A newly connected output always starts with a 100% limit.
            if let Some(previous) = raw_state.as_ref() {
                for device in &mut state.outputs {
                    if let Some(old) = previous.device(ChannelKind::Output, &device.name)
                        && old.available
                        && device.available
                    {
                        device.volume_limit = old.volume_limit;
                    }
                }
            }
            *raw_state = Some(state);
            *read_error = None;
            if clear_write_error {
                *write_error = None;
            }
            *read_retry_backoff = READ_RETRY_BACKOFF_MIN;
            overrides.retain(|target, _| pending.contains_key(target));
            true
        }
        Err(err) => {
            *read_error = Some(err);
            *raw_state = None;
            let delay = *read_retry_backoff;
            *read_retry_backoff = (delay * 2).min(READ_RETRY_BACKOFF_MAX);
            schedule_deadline_min(refresh_deadline, Instant::now() + delay);
            overrides.retain(|target, _| pending.contains_key(target));
            false
        }
    }
}

fn publish_snapshot(
    snapshot_tx: &watch::Sender<BackendSnapshot>,
    raw_state: &Option<AudioState>,
    overrides: &BTreeMap<VolumeTarget, i32>,
    read_error: &Option<String>,
    write_error: &Option<String>,
    sub_error: &Option<String>,
) {
    let mut state = raw_state.clone();
    if let Some(state) = &mut state {
        for (target, value) in overrides {
            if let Some(device) = state.device_mut(target.channel, &target.device) {
                device.volume = (*value).clamp(0, device.volume_limit);
            }
        }
    }
    let next = BackendSnapshot {
        state,
        error: write_error
            .clone()
            .or_else(|| read_error.clone())
            .or_else(|| sub_error.clone()),
    };
    snapshot_tx.send_if_modified(|old| {
        if *old == next {
            false
        } else {
            *old = next;
            true
        }
    });
}

pub(crate) async fn run_backend(
    options: AudioOptions,
    mut cmd_rx: mpsc::Receiver<BackendCmd>,
    snapshot_tx: watch::Sender<BackendSnapshot>,
) {
    let (sub_tx, mut sub_rx) = mpsc::channel::<SubMsg>(SUB_QUEUE_CAPACITY);
    let (resume_tx, resume_rx) = watch::channel(0u64);
    let _sub_guard = TaskGuard(tokio::spawn(subscription_loop(
        options.clone(),
        sub_tx,
        resume_rx,
    )));

    let mut raw_state: Option<AudioState> = None;
    let mut read_error: Option<String> = None;
    let mut write_error: Option<String> = None;
    let mut sub_error: Option<String> = None;
    let mut overrides: BTreeMap<VolumeTarget, i32> = BTreeMap::new();
    let mut pending_volumes: BTreeMap<VolumeTarget, i32> = BTreeMap::new();
    let mut volume_deadline: Option<Instant> = None;
    let mut refresh_deadline: Option<Instant> = Some(Instant::now());
    let mut read_retry_backoff = READ_RETRY_BACKOFF_MIN;
    let mut clear_write_on_refresh = false;
    let mut immediate_queue: VecDeque<WriteOp> = VecDeque::new();

    loop {
        tokio::select! {
            command = cmd_rx.recv() => {
                let Some(command) = command else {
                    if !pending_volumes.is_empty() {
                        flush_pending_volumes(
                            &options,
                            &raw_state,
                            &mut pending_volumes,
                            &mut overrides,
                            &mut write_error,
                            &mut refresh_deadline,
                            &mut clear_write_on_refresh,
                        ).await;
                    }
                    publish_snapshot(
                        &snapshot_tx,
                        &raw_state,
                        &overrides,
                        &read_error,
                        &write_error,
                        &sub_error,
                    );
                    break;
                };
                match command {
                    BackendCmd::OutputLimit {device, percent} => {
                        let target = VolumeTarget {channel: ChannelKind::Output, device};
                        // Recheck an already committed level before reducing it. An
                        // external mixer may have lowered it since the last event.
                        if !pending_volumes.contains_key(&target) {
                            refresh_and_confirm(
                                &options, &mut raw_state, &mut read_error, &mut write_error,
                                false, &mut overrides, &pending_volumes, &mut refresh_deadline,
                                &mut read_retry_backoff,
                            ).await;
                        }
                        if let Some(output) = raw_state.as_mut()
                            .and_then(|s| s.device_mut(ChannelKind::Output, &target.device))
                            .filter(|d| d.is_default && d.available)
                            && super::OUTPUT_LIMITS.contains(&percent)
                        {
                            let previous = output.volume_limit;
                            output.volume_limit = percent;
                            let value = pending_volumes.get(&target).copied().unwrap_or(output.volume);
                            if percent <= previous && value > percent {
                                queue_volume(
                                    &raw_state, &mut pending_volumes, &mut overrides,
                                    &mut volume_deadline, target, percent,
                                );
                            }
                        }
                    }
                    BackendCmd::Write(op) => {
                        if is_route_change(&op) && !pending_volumes.is_empty() {
                            volume_deadline = None;
                            flush_pending_volumes(
                                &options,
                                &raw_state,
                                &mut pending_volumes,
                                &mut overrides,
                                &mut write_error,
                                &mut refresh_deadline,
                                &mut clear_write_on_refresh,
                            ).await;
                        }
                        match op {
                            WriteOp::SetVolume { channel, value, device } => {
                                if let Some(target) =
                                    resolve_volume_target(&raw_state, channel, device.as_deref())
                                {
                                    queue_volume(
                                        &raw_state,
                                        &mut pending_volumes,
                                        &mut overrides,
                                        &mut volume_deadline,
                                        target,
                                        value,
                                    );
                                } else {
                                    force_refresh(&mut refresh_deadline);
                                }
                            }
                            WriteOp::Adjust { channel, delta, device } => {
                                let existing_target = resolve_volume_target(
                                    &raw_state,
                                    channel,
                                    device.as_deref(),
                                );
                                let mut applied = false;
                                if let Some(target) = &existing_target
                                    && let Some(base) = overrides.get(target).copied()
                                {
                                    let value = base.saturating_add(delta);
                                    queue_volume(
                                        &raw_state,
                                        &mut pending_volumes,
                                        &mut overrides,
                                        &mut volume_deadline,
                                        target.clone(),
                                        value,
                                    );
                                    applied = true;
                                }
                                if !applied {
                                    let refreshed = refresh_and_confirm(
                                        &options,
                                        &mut raw_state,
                                        &mut read_error,
                                        &mut write_error,
                                        false,
                                        &mut overrides,
                                        &pending_volumes,
                                        &mut refresh_deadline,
                                        &mut read_retry_backoff,
                                    ).await;
                                    if refreshed {
                                        let target = match device.as_deref() {
                                            Some(name) => raw_state.as_ref().and_then(|state| {
                                                state.device(channel, name).map(|_| VolumeTarget {
                                                    channel,
                                                    device: name.to_owned(),
                                                })
                                            }),
                                            None => raw_state.as_ref().and_then(|state| {
                                                VolumeTarget::for_default(state, channel)
                                            }),
                                        };
                                        if let Some(target) = target {
                                            let base = overrides.get(&target).copied().or_else(|| {
                                                raw_state
                                                    .as_ref()
                                                    .and_then(|state| {
                                                        state.device(target.channel, &target.device)
                                                    })
                                                    .map(|device| device.volume)
                                            });
                                            // An external mixer can exceed the chosen cap.
                                            // Scrolling up must never turn it down.
                                            if let Some(base) = base
                                                && (delta < 0 || base < target.limit(&raw_state))
                                            {
                                                let value = base.saturating_add(delta);
                                                queue_volume(
                                                    &raw_state,
                                                    &mut pending_volumes,
                                                    &mut overrides,
                                                    &mut volume_deadline,
                                                    target,
                                                    value,
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                            WriteOp::ToggleMute { channel, device } => {
                                if let Some(target) =
                                    resolve_volume_target(&raw_state, channel, device.as_deref())
                                {
                                    immediate_queue.push_back(WriteOp::ToggleMute {
                                        channel,
                                        device: Some(target.device),
                                    });
                                } else {
                                    force_refresh(&mut refresh_deadline);
                                }
                            }
                            WriteOp::SetMute { channel, muted, device } => {
                                if let Some(target) =
                                    resolve_volume_target(&raw_state, channel, device.as_deref())
                                {
                                    immediate_queue.push_back(WriteOp::SetMute {
                                        channel,
                                        muted,
                                        device: Some(target.device),
                                    });
                                } else {
                                    force_refresh(&mut refresh_deadline);
                                }
                            }
                            WriteOp::OpenSettings => {
                                if let Err(err) = open_sound_settings(&options).await {
                                    write_error = Some(err);
                                }
                            }
                            route @ (WriteOp::SetDefault { .. } | WriteOp::SetProfile { .. }) => {
                                immediate_queue.push_back(route);
                            }
                        }
                    }
                    BackendCmd::Resume => {
                        resume_tx.send_modify(|generation| {
                            *generation = generation.wrapping_add(1);
                        });
                        write_error = None;
                        clear_write_on_refresh = false;
                        read_retry_backoff = READ_RETRY_BACKOFF_MIN;
                        if !pending_volumes.is_empty() {
                            volume_deadline = None;
                            flush_pending_volumes(
                                &options,
                                &raw_state,
                                &mut pending_volumes,
                                &mut overrides,
                                &mut write_error,
                                &mut refresh_deadline,
                                &mut clear_write_on_refresh,
                            ).await;
                        }
                        force_refresh(&mut refresh_deadline);
                    }
                    BackendCmd::Refresh => {
                        force_refresh(&mut refresh_deadline);
                        clear_write_on_refresh = true;
                    }
                }
            }
            message = sub_rx.recv() => {
                match message {
                    Some(SubMsg::Event) => {
                        throttle_refresh(&mut refresh_deadline);
                        clear_write_on_refresh = true;
                    }
                    Some(SubMsg::Up) => {
                        let was_down = sub_error.take().is_some();
                        if was_down || raw_state.is_none() || read_error.is_some() {
                            force_refresh(&mut refresh_deadline);
                            clear_write_on_refresh = true;
                        }
                    }
                    Some(SubMsg::Down) => {
                        sub_error = Some("Audio event stream disconnected; retrying".to_owned());
                    }
                    None => {
                        sub_error = Some("Audio event stream stopped".to_owned());
                    }
                }
            }
            _ = sleep_until_opt(volume_deadline) => {
                volume_deadline = None;
                flush_pending_volumes(
                    &options,
                    &raw_state,
                    &mut pending_volumes,
                    &mut overrides,
                    &mut write_error,
                    &mut refresh_deadline,
                    &mut clear_write_on_refresh,
                ).await;
            }
            _ = sleep_until_opt(refresh_deadline) => {
                refresh_deadline = None;
                let clear_write_error = std::mem::take(&mut clear_write_on_refresh);
                refresh_and_confirm(
                    &options,
                    &mut raw_state,
                    &mut read_error,
                    &mut write_error,
                    clear_write_error,
                    &mut overrides,
                    &pending_volumes,
                    &mut refresh_deadline,
                    &mut read_retry_backoff,
                ).await;
            }
        }

        while let Some(op) = immediate_queue.pop_front() {
            if let Some(check) = immediate_check(&op)
                && !immediate_check_present(&raw_state, &check)
            {
                write_error = Some("Audio device is no longer available".to_owned());
                clear_write_on_refresh = false;
                force_refresh(&mut refresh_deadline);
                continue;
            }
            let route = is_route_change(&op);
            match execute_immediate_write(&options, op).await {
                Ok(()) => {
                    write_error = None;
                    clear_write_on_refresh = false;
                    if route {
                        refresh_and_confirm(
                            &options,
                            &mut raw_state,
                            &mut read_error,
                            &mut write_error,
                            false,
                            &mut overrides,
                            &pending_volumes,
                            &mut refresh_deadline,
                            &mut read_retry_backoff,
                        )
                        .await;
                    } else {
                        force_refresh(&mut refresh_deadline);
                    }
                }
                Err(err) => {
                    write_error = Some(err);
                    clear_write_on_refresh = false;
                    force_refresh(&mut refresh_deadline);
                }
            }
        }

        publish_snapshot(
            &snapshot_tx,
            &raw_state,
            &overrides,
            &read_error,
            &write_error,
            &sub_error,
        );
    }
}

async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending::<()>().await,
    }
}

fn spawn_subscription(options: &AudioOptions) -> std::io::Result<Child> {
    Command::new(&options.program)
        .arg("subscribe")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
}

async fn subscription_loop(
    options: AudioOptions,
    tx: mpsc::Sender<SubMsg>,
    mut resume: watch::Receiver<u64>,
) {
    let mut backoff = SUBSCRIBE_BACKOFF_MIN;
    loop {
        let mut child = match spawn_subscription(&options) {
            Ok(child) => child,
            Err(_) => {
                if tx.send(SubMsg::Down).await.is_err() {
                    return;
                }
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    changed = resume.changed() => {
                        if changed.is_err() {
                            return;
                        }
                        let _ = resume.borrow_and_update();
                        backoff = SUBSCRIBE_BACKOFF_MIN;
                        continue;
                    }
                }
                backoff = (backoff * 2).min(SUBSCRIBE_BACKOFF_MAX);
                continue;
            }
        };
        let Some(mut stdout) = child.stdout.take() else {
            let _ = child.start_kill();
            let _ = child.wait().await;
            if tx.send(SubMsg::Down).await.is_err() {
                return;
            }
            tokio::select! {
                _ = tokio::time::sleep(backoff) => {}
                changed = resume.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    let _ = resume.borrow_and_update();
                    backoff = SUBSCRIBE_BACKOFF_MIN;
                    continue;
                }
            }
            backoff = (backoff * 2).min(SUBSCRIBE_BACKOFF_MAX);
            continue;
        };
        let started = Instant::now();
        let mut up_sent = false;
        let mut grace = Some(Instant::now() + SUBSCRIBE_STABLE_AFTER);
        let mut line: Vec<u8> = Vec::with_capacity(256);
        let mut buf = [0u8; 1024];
        let mut restart = false;
        let mut backend_gone = false;
        loop {
            tokio::select! {
                _ = sleep_until_opt(grace), if !up_sent => {
                    up_sent = true;
                    grace = None;
                    if tx.send(SubMsg::Up).await.is_err() {
                        backend_gone = true;
                        break;
                    }
                }
                read = stdout.read(&mut buf) => {
                    match read {
                        Ok(0) => break,
                        Ok(n) => {
                            for &byte in &buf[..n] {
                                if byte == b'\n' {
                                    let text = String::from_utf8_lossy(&line);
                                    if is_relevant_subscription_event(&text) {
                                        if !up_sent {
                                            up_sent = true;
                                            grace = None;
                                            if tx.send(SubMsg::Up).await.is_err() {
                                                backend_gone = true;
                                                break;
                                            }
                                        }
                                        let _ = tx.try_send(SubMsg::Event);
                                    }
                                    line.clear();
                                } else if line.len() < MAX_SUB_LINE_BYTES {
                                    line.push(byte);
                                }
                            }
                            if backend_gone {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                changed = resume.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    let _ = resume.borrow_and_update();
                    restart = true;
                    break;
                }
            }
        }
        let _ = child.start_kill();
        let _ = child.wait().await;
        if backend_gone {
            return;
        }
        if restart {
            backoff = SUBSCRIBE_BACKOFF_MIN;
            continue;
        }
        if started.elapsed() >= SUBSCRIBE_HEALTHY_RUN {
            backoff = SUBSCRIBE_BACKOFF_MIN;
        }
        if tx.send(SubMsg::Down).await.is_err() {
            return;
        }
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            changed = resume.changed() => {
                if changed.is_err() {
                    return;
                }
                let _ = resume.borrow_and_update();
                backoff = SUBSCRIBE_BACKOFF_MIN;
                continue;
            }
        }
        backoff = (backoff * 2).min(SUBSCRIBE_BACKOFF_MAX);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn raw(pct: u32) -> u64 {
        (u64::from(pct) * 65536 + 50) / 100
    }

    #[test]
    fn converts_pactl_volume_to_percent() {
        assert_eq!(volume_percent_from_pactl(0), 0);
        assert_eq!(volume_percent_from_pactl(16384), 25);
        assert_eq!(volume_percent_from_pactl(32768), 50);
        assert_eq!(volume_percent_from_pactl(49152), 75);
        assert_eq!(volume_percent_from_pactl(65536), 100);
        assert_eq!(volume_percent_from_pactl(98304), 150);
        assert_eq!(volume_percent_from_pactl(131072), 200);
        assert_eq!(volume_percent_from_pactl(u64::MAX), 200);
    }

    #[test]
    fn parses_json_and_text_info() {
        let json_info =
            r#"{"default_sink_name":"alsa_output.speaker","default_source_name":"alsa_input.mic"}"#;
        assert_eq!(
            parse_info(json_info).unwrap(),
            (
                Some("alsa_output.speaker".to_owned()),
                Some("alsa_input.mic".to_owned())
            )
        );
        let null_info = r#"{"default_sink_name":null,"default_source_name":""}"#;
        assert_eq!(parse_info(null_info).unwrap(), (None, None));
        let text_info =
            "Server Name: PipeWire\nDefault Sink: sink.one\nDefault Source: source.one\n";
        assert_eq!(
            parse_info(text_info).unwrap(),
            (Some("sink.one".to_owned()), Some("source.one".to_owned()))
        );
        assert!(parse_info("not audio info").is_err());
        assert!(parse_info("{bad json").is_err());
    }

    #[test]
    fn parses_devices_with_defaults_volumes_and_availability() {
        let items = json!([
            {
                "index": 1,
                "name": "alsa_output.speaker",
                "description": "Built-in Audio",
                "properties": {"node.nick": "Speakers", "device.description": "Built-in Audio Analog Stereo"},
                "ports": [{"name": "speaker", "availability": "available"}],
                "volume": {
                    "front-left": {"value": raw(50)},
                    "front-right": {"value": raw(75)}
                },
                "mute": true
            },
            {
                "name": "bluez_output.AA_BB.1",
                "description": "Headset",
                "properties": {"device.bus": "bluetooth", "device.description": "Desk Headset"},
                "ports": [{"availability": "not available"}],
                "volume": {"mono": {"value": raw(40)}},
                "mute": false
            },
            {
                "name": "hdmi-unplugged",
                "description": "HDMI",
                "ports": [{"availability": "not available"}],
                "volume": {"mono": {"value": raw(30)}},
                "mute": false
            }
        ]);
        let devices = parse_devices_json(
            &items.to_string(),
            ChannelKind::Output,
            Some("alsa_output.speaker"),
        )
        .unwrap();
        assert_eq!(devices.len(), 3);
        assert_eq!(devices[0].label, "Speakers");
        assert_eq!(devices[0].description, "Built-in Audio");
        assert_eq!(devices[0].volume, 75);
        assert!(devices[0].muted);
        assert!(devices[0].available);
        assert!(devices[0].is_default);
        assert!(!devices[0].bluetooth);
        assert_eq!(devices[0].channel, ChannelKind::Output);

        assert!(devices[1].bluetooth);
        assert_eq!(devices[1].label, "Desk Headset");
        assert!(!devices[1].available);
        assert!(!devices[1].is_default);

        assert!(!devices[2].available);
    }

    #[test]
    fn filters_monitor_sources_and_marks_default_input() {
        let items = json!([
            {
                "name": "alsa_output.speaker.monitor",
                "description": "Monitor of Speakers",
                "properties": {"device.class": "monitor"},
                "volume": {"mono": {"value": raw(100)}},
                "mute": false,
                "ports": []
            },
            {
                "name": "alsa_input.mic",
                "description": "Internal Microphone",
                "properties": {"device.description": "Internal Microphone"},
                "volume": {"mono": {"value": raw(25)}},
                "mute": false,
                "ports": [{"availability": "unknown"}]
            },
            {
                "name": "bluez_input.headset",
                "description": "Headset",
                "properties": {"device.bus": "bluetooth"},
                "monitor_of_sink": "something",
                "volume": {"mono": {"value": raw(10)}},
                "mute": true,
                "ports": []
            }
        ]);
        let devices = parse_devices_json(
            &items.to_string(),
            ChannelKind::Input,
            Some("alsa_input.mic"),
        )
        .unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].name, "alsa_input.mic");
        assert_eq!(devices[0].volume, 25);
        assert!(devices[0].is_default);
        assert!(devices[0].available);

        let without_monitor_flag = json!([
            {
                "name": "bluez_input.headset",
                "description": "Headset",
                "properties": {"device.bus": "bluetooth"},
                "volume": {"mono": {"value": raw(50)}},
                "mute": false,
                "ports": []
            }
        ]);
        let devices = parse_devices_json(
            &without_monitor_flag.to_string(),
            ChannelKind::Input,
            Some("bluez_input.headset"),
        )
        .unwrap();
        assert_eq!(devices.len(), 1);
        assert!(devices[0].bluetooth);
        assert_eq!(devices[0].label, "Headset");
        assert_eq!(devices[0].channel, ChannelKind::Input);
    }

    #[test]
    fn device_list_is_capped_but_keeps_default() {
        let mut items = Vec::new();
        for i in 0..(MAX_DEVICES + 5) {
            items.push(json!({
                "name": format!("sink-{i}"),
                "description": format!("Sink {i}"),
                "volume": {"mono": {"value": raw(50)}},
                "mute": false,
                "ports": []
            }));
        }
        let devices = parse_devices_json(
            &Value::Array(items).to_string(),
            ChannelKind::Output,
            Some(&format!("sink-{}", MAX_DEVICES + 2)),
        )
        .unwrap();
        assert_eq!(devices.len(), MAX_DEVICES);
        assert!(
            devices
                .iter()
                .any(|d| d.name == format!("sink-{}", MAX_DEVICES + 2) && d.is_default)
        );
    }

    #[test]
    fn parses_bluetooth_cards_and_profiles() {
        let cards = json!([
            {
                "name": "bluez_card.AA_BB_CC_DD_EE_FF",
                "properties": {"device.bus": "bluetooth", "device.description": "Desk Headset"},
                "profiles": {
                    "headset-head-unit": {"description": "Headset Head Unit", "available": true},
                    "a2dp-sink": {"description": "High Fidelity Playback", "available": true},
                    "off": {"description": "Off", "available": false}
                },
                "active_profile": "a2dp-sink"
            },
            {
                "name": "alsa_card.pci-0000",
                "properties": {"device.bus": "pci"},
                "profiles": {"output:analog-stereo": {"description": "Analog", "available": true}},
                "active_profile": "output:analog-stereo"
            },
            {
                "name": "bluez_card.11_22",
                "properties": {"device.bus": "bluetooth"},
                "profiles": {"a2dp-sink": {"description": "A2DP"}},
                "active_profile": {"name": "a2dp-sink"}
            }
        ]);
        let parsed = parse_cards_json(&cards.to_string()).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].label, "Desk Headset");
        assert_eq!(parsed[0].active_profile.as_deref(), Some("a2dp-sink"));
        let names: Vec<&str> = parsed[0].profiles.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["a2dp-sink", "headset-head-unit", "off"]);
        assert!(!parsed[0].profiles[2].available);
        assert!(parsed[0].profiles[0].available);
        assert_eq!(parsed[1].active_profile.as_deref(), Some("a2dp-sink"));
        assert!(parsed[1].profiles[0].available);
    }

    #[test]
    fn recognizes_relevant_subscription_events() {
        assert!(is_relevant_subscription_event("Event 'change' on sink #42"));
        assert!(is_relevant_subscription_event("Event 'new' on source #9"));
        assert!(is_relevant_subscription_event("Event 'change' on card #3"));
        assert!(is_relevant_subscription_event(
            "Event 'change' on server #0"
        ));
        assert!(!is_relevant_subscription_event(
            "Event 'change' on sink-input #7"
        ));
        assert!(!is_relevant_subscription_event(
            "Event 'change' on client #1"
        ));
        assert!(!is_relevant_subscription_event("garbage"));
    }

    #[test]
    fn command_labels_avoid_leaking_arguments() {
        assert_eq!(
            command_label(&["--format=json", "list", "sinks"]),
            "pactl list sinks"
        );
        assert_eq!(
            command_label(&["set-sink-volume", "@DEFAULT_SINK@", "50%"]),
            "pactl set-sink-volume"
        );
        assert_eq!(command_label(&["--format=json", "info"]), "pactl info");
    }
}
