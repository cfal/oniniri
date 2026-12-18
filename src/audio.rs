//! Sound service: bar indicator, audio panel and routing controls.
//!
//! State is read from the PulseAudio-compatible PipeWire server through
//! bounded `pactl` commands. A long-lived `pactl subscribe` process triggers
//! refreshes after changes. All mutations are coalesced where appropriate and
//! issued as argv-only commands, never through a shell.

mod pactl;

use crate::model::{Action, Command, Context, Icon, Item, Panel, Row, Service, Settings, View};
use crate::panels::{StatusMarker, status_marker_icon};
use pactl::{
    AudioOptions, AudioState, BackendCmd, BackendSnapshot, BtCard, ChannelKind, Device, WriteOp,
};
use tokio::sync::{mpsc, watch};

const MODULE_ID: &str = "sound";
const PANEL_ID: &str = "audio";
const VOLUME_STEP: i32 = 5;
const MAX_OUTPUT_VOLUME: i32 = 200;
const OUTPUT_LIMITS: [i32; 3] = [100, 150, MAX_OUTPUT_VOLUME];
const MAX_LISTED_DEVICES: usize = 16;
const MAX_LISTED_CARDS: usize = 8;
const MAX_LISTED_PROFILES: usize = 8;
const MAX_LABEL_CHARS: usize = 42;
const MAX_TOOLTIP_CHARS: usize = 160;
const MAX_DETAIL_DEVICE_CHARS: usize = 18;
const MAX_PEER_ARG_CHARS: usize = 512;
const GRACEFUL_SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(2500);

/// Run the audio service until the command channel closes.
pub async fn run(mut ctx: Context) {
    let options = AudioOptions::from_env();
    run_with_options(&mut ctx, options).await;
}

async fn run_with_options(ctx: &mut Context, options: AudioOptions) {
    let mut settings = ctx.settings.clone();
    let mut current_settings = settings.borrow_and_update().clone();
    let mut settings_open = true;

    let (cmd_tx, cmd_rx) = mpsc::channel::<BackendCmd>(pactl::BACKEND_QUEUE_CAPACITY);
    let (snapshot_tx, mut snapshot_rx) = watch::channel(BackendSnapshot::default());
    let backend = AbortOnDrop::new(tokio::spawn(pactl::run_backend(
        options,
        cmd_rx,
        snapshot_tx,
    )));

    let mut snapshot = snapshot_rx.borrow_and_update().clone();
    let mut backend_open = true;
    ctx.publish(build_view(&snapshot, &current_settings));

    loop {
        let mut publish = false;
        tokio::select! {
            command = ctx.commands.recv() => match command {
                Some(command) => {
                    if let Some(translated) = translate_command(&command) {
                        let _ = cmd_tx.send(translated).await;
                    }
                }
                None => break,
            },
            changed = snapshot_rx.changed(), if backend_open => {
                if changed.is_ok() {
                    snapshot = snapshot_rx.borrow_and_update().clone();
                } else {
                    backend_open = false;
                    snapshot.error = Some("Audio service stopped".to_owned());
                }
                publish = true;
            }
            changed = settings.changed(), if settings_open => match changed {
                Ok(()) => {
                    current_settings = settings.borrow_and_update().clone();
                    publish = true;
                }
                Err(_) => {
                    settings_open = false;
                }
            }
        }
        if publish {
            ctx.publish(build_view(&snapshot, &current_settings));
        }
    }

    drop(cmd_tx);
    backend.finish(GRACEFUL_SHUTDOWN_TIMEOUT).await;
    let final_snapshot = snapshot_rx.borrow_and_update().clone();
    ctx.publish(build_view(&final_snapshot, &current_settings));
}

struct AbortOnDrop(Option<tokio::task::JoinHandle<()>>);

impl AbortOnDrop {
    fn new(handle: tokio::task::JoinHandle<()>) -> Self {
        Self(Some(handle))
    }

    async fn finish(mut self, timeout: std::time::Duration) {
        let finished = {
            let Some(handle) = self.0.as_mut() else {
                return;
            };
            tokio::time::timeout(timeout, &mut *handle).await.is_ok()
        };
        if finished {
            self.0.take();
        } else if let Some(handle) = self.0.take() {
            handle.abort();
            let _ = handle.await;
        }
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

fn parse_channel(target: &str) -> Option<ChannelKind> {
    match target.trim().to_ascii_lowercase().as_str() {
        "" | "sink" | "output" | "outputs" | "speaker" => Some(ChannelKind::Output),
        "source" | "input" | "inputs" | "mic" | "microphone" => Some(ChannelKind::Input),
        _ => None,
    }
}

fn valid_peer_arg(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_PEER_ARG_CHARS
        && !value.starts_with('-')
        && !value.chars().any(|c| c == '\0' || c.is_control())
}

fn optional_device_input(command: &Command) -> Option<Option<String>> {
    if command.input.is_empty() {
        Some(None)
    } else if valid_peer_arg(&command.input) {
        Some(Some(command.input.clone()))
    } else {
        None
    }
}

fn translate_command(command: &Command) -> Option<BackendCmd> {
    if command.service != Service::Audio {
        return None;
    }
    let verb = command.verb.as_str();
    let make = |op: WriteOp| Some(BackendCmd::Write(op));
    match verb {
        "resume" => Some(BackendCmd::Resume),
        "refresh" => Some(BackendCmd::Refresh),
        "output-limit"
            if command.target == "sink"
                && valid_peer_arg(&command.input)
                && OUTPUT_LIMITS.contains(&command.value) =>
        {
            Some(BackendCmd::OutputLimit {
                device: command.input.clone(),
                percent: command.value,
            })
        }
        "set-volume" | "volume" => {
            let channel = parse_channel(&command.target)?;
            let device = optional_device_input(command)?;
            make(WriteOp::SetVolume {
                channel,
                value: command.value.clamp(0, channel.maximum()),
                device,
            })
        }
        "adjust" => {
            let channel = parse_channel(&command.target)?;
            let device = optional_device_input(command)?;
            let delta = if command.value == 0 {
                VOLUME_STEP
            } else {
                command.value.clamp(-100, 100)
            };
            make(WriteOp::Adjust {
                channel,
                delta,
                device,
            })
        }
        "volume-up" | "increase" => {
            let channel = parse_channel(&command.target)?;
            let device = optional_device_input(command)?;
            let step = if command.value > 0 {
                command.value.clamp(1, 100)
            } else {
                VOLUME_STEP
            };
            make(WriteOp::Adjust {
                channel,
                delta: step,
                device,
            })
        }
        "volume-down" | "decrease" => {
            let channel = parse_channel(&command.target)?;
            let device = optional_device_input(command)?;
            let step = if command.value != 0 {
                command.value.unsigned_abs().min(100) as i32
            } else {
                VOLUME_STEP
            };
            make(WriteOp::Adjust {
                channel,
                delta: -step,
                device,
            })
        }
        "mute" | "toggle-mute" => {
            let channel = parse_channel(&command.target)?;
            let device = optional_device_input(command)?;
            make(WriteOp::ToggleMute { channel, device })
        }
        "set-mute" => {
            let channel = parse_channel(&command.target)?;
            let device = optional_device_input(command)?;
            make(WriteOp::SetMute {
                channel,
                muted: command.value != 0,
                device,
            })
        }
        "set-default" => {
            let channel = parse_channel(&command.input)?;
            if !valid_peer_arg(&command.target) {
                return None;
            }
            make(WriteOp::SetDefault {
                channel,
                device: command.target.clone(),
            })
        }
        "set-default-sink" | "set-default-output" => {
            if !valid_peer_arg(&command.target) {
                return None;
            }
            make(WriteOp::SetDefault {
                channel: ChannelKind::Output,
                device: command.target.clone(),
            })
        }
        "set-default-source" | "set-default-input" => {
            if !valid_peer_arg(&command.target) {
                return None;
            }
            make(WriteOp::SetDefault {
                channel: ChannelKind::Input,
                device: command.target.clone(),
            })
        }
        "set-profile" | "set-card-profile" | "profile" => {
            let profile = command.input.as_str();
            if !valid_peer_arg(&command.target) || !valid_peer_arg(profile) {
                return None;
            }
            make(WriteOp::SetProfile {
                card: command.target.clone(),
                profile: profile.to_owned(),
            })
        }
        "open-settings" | "open-sound-settings" | "sound-settings" => make(WriteOp::OpenSettings),
        _ => None,
    }
}

fn one_line(input: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut previous_space = false;
    for c in input.chars() {
        let c = if c.is_control() || c.is_whitespace() {
            if previous_space {
                continue;
            }
            previous_space = true;
            ' '
        } else {
            previous_space = false;
            c
        };
        out.push(c);
    }
    let trimmed = out.trim();
    let mut iter = trimmed.chars();
    let mut short: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        short.push('…');
    }
    short
}

fn sound_icon(snapshot: &BackendSnapshot, settings: &Settings) -> Icon {
    if let Some(name) = settings
        .config
        .icons
        .get(MODULE_ID)
        .filter(|name| !name.is_empty())
    {
        return Icon::Name(name.clone());
    }
    let name = match snapshot.state.as_ref().and_then(AudioState::default_output) {
        None => "audio-volume-muted-symbolic",
        Some(device) if device.muted || device.volume <= 0 => "audio-volume-muted-symbolic",
        Some(device) if device.bluetooth => "audio-headphones-symbolic",
        Some(device) if device.volume <= 33 => "audio-volume-low-symbolic",
        Some(device) if device.volume <= 66 => "audio-volume-medium-symbolic",
        Some(_) => "audio-volume-high-symbolic",
    };
    Icon::Name(name.to_owned())
}

fn sound_detail(output: Option<&Device>) -> String {
    match output {
        Some(device) => {
            let level = if device.muted {
                "Muted".to_owned()
            } else {
                format!("{}%", device.volume)
            };
            let device = one_line(&device.label, MAX_DETAIL_DEVICE_CHARS);
            if device.is_empty() {
                level
            } else {
                format!("{level} \u{b7} {device}")
            }
        }
        None => "No output".to_owned(),
    }
}

fn build_sound_item(snapshot: &BackendSnapshot, settings: &Settings) -> Item {
    let state = snapshot.state.as_ref();
    let output = state.and_then(AudioState::default_output);
    let input = state.and_then(AudioState::default_input);
    let text = match output {
        Some(device) => device.volume.to_string(),
        None => "—".to_owned(),
    };
    let mut tooltip_lines = Vec::new();
    match output {
        Some(device) => tooltip_lines.push(format!(
            "Output: {} · {}%{}",
            one_line(&device.label, 48),
            device.volume,
            if device.muted { " · muted" } else { "" }
        )),
        None => tooltip_lines.push("No output device".to_owned()),
    }
    match input {
        Some(device) => tooltip_lines.push(format!(
            "Input: {} · {}%{}",
            one_line(&device.label, 48),
            device.volume.clamp(0, 100),
            if device.muted { " · muted" } else { "" }
        )),
        None => tooltip_lines.push("No input device".to_owned()),
    }
    if let Some(error) = &snapshot.error {
        tooltip_lines.push(one_line(error, MAX_TOOLTIP_CHARS));
    }
    let mut right = bound_command("mute", "sink", output);
    right.value = 0;
    let mut up = bound_command("adjust", "sink", output);
    up.value = VOLUME_STEP;
    let mut down = bound_command("adjust", "sink", output);
    down.value = -VOLUME_STEP;
    Item {
        id: MODULE_ID.to_owned(),
        text,
        detail: sound_detail(output),
        indicator: None,
        tooltip: tooltip_lines.join("\n"),
        icon: Some(sound_icon(snapshot, settings)),
        background: None,
        foreground: None,
        left: Action::Panel(PANEL_ID.to_owned()),
        right: Action::Send(right),
        middle: Action::Send(Command::new(Service::Audio, "open-settings", "")),
        up: Action::Send(up),
        down: Action::Send(down),
    }
}

fn bound_command(verb: &str, target: &str, device: Option<&Device>) -> Command {
    let mut command = Command::new(Service::Audio, verb, target);
    if let Some(device) = device
        && valid_peer_arg(&device.name)
    {
        command.input = device.name.clone();
    }
    command
}

fn disabled_item(
    id: &str,
    text: impl Into<String>,
    tooltip: impl Into<String>,
    icon: Option<&str>,
) -> Item {
    Item {
        id: id.to_owned(),
        text: text.into(),
        tooltip: tooltip.into(),
        icon: icon.map(|name| Icon::Name(name.to_owned())),
        left: Action::None,
        ..Default::default()
    }
}

fn channel_device_icon(channel: ChannelKind) -> &'static str {
    match channel {
        ChannelKind::Output => "audio-speakers-symbolic",
        ChannelKind::Input => "audio-input-microphone-symbolic",
    }
}

fn mute_action_icon(channel: ChannelKind, muted: bool) -> &'static str {
    match (channel, muted) {
        (ChannelKind::Output, true) => "audio-volume-high-symbolic",
        (ChannelKind::Output, false) => "audio-volume-muted-symbolic",
        (ChannelKind::Input, true) => "microphone-sensitivity-high-symbolic",
        (ChannelKind::Input, false) => "microphone-sensitivity-muted-symbolic",
    }
}

fn device_button(prefix: &str, index: usize, device: &Device) -> Item {
    let marker = if device.is_default {
        StatusMarker::Enabled
    } else {
        StatusMarker::Disabled
    };
    let suffix = if device.available {
        ""
    } else {
        " (unavailable)"
    };
    let text = format!("{}{suffix}", one_line(&device.label, MAX_LABEL_CHARS));
    let mut notes = vec![if device.is_default {
        "default device"
    } else {
        "not default device"
    }];
    if device.bluetooth {
        notes.push("Bluetooth");
    }
    if !device.available {
        notes.push("unavailable");
    }
    let tooltip = format!(
        "{} ({})",
        one_line(&device.description, MAX_TOOLTIP_CHARS),
        notes.join(", ")
    );
    let left = if device.available && valid_peer_arg(&device.name) {
        let verb = match device.channel {
            ChannelKind::Output => "set-default-sink",
            ChannelKind::Input => "set-default-source",
        };
        Action::Send(Command::new(Service::Audio, verb, device.name.clone()))
    } else {
        Action::None
    };
    Item {
        id: format!("{prefix}-device-{index}"),
        text,
        tooltip,
        icon: Some(status_marker_icon(marker)),
        left,
        ..Default::default()
    }
}

fn mute_button(channel: ChannelKind, device: &Device) -> Item {
    let (prefix, label) = match channel {
        ChannelKind::Output => ("output", "output"),
        ChannelKind::Input => ("input", "input"),
    };
    let mut command = Command::new(Service::Audio, "set-mute", channel.target_name())
        .value(if device.muted { 0 } else { 1 });
    if valid_peer_arg(&device.name) {
        command.input = device.name.clone();
    }
    Item {
        id: format!("{prefix}-mute"),
        text: if device.muted {
            format!("Unmute {label}")
        } else {
            format!("Mute {label}")
        },
        tooltip: if device.muted {
            format!("Unmute the default {label}")
        } else {
            format!("Mute the default {label}")
        },
        icon: Some(Icon::Name(
            mute_action_icon(channel, device.muted).to_owned(),
        )),
        left: Action::Send(command),
        ..Default::default()
    }
}

fn output_limits(device: &Device) -> Row {
    Row::Buttons(
        OUTPUT_LIMITS
            .into_iter()
            .map(|percent| {
                let selected = device.volume_limit == percent;
                let mut tooltip = format!("Set the output limit to {percent}%");
                if selected {
                    tooltip.push_str(" (selected)");
                }
                if percent > 100 {
                    tooltip.push_str(". Boosting above 100% can distort sound.");
                }
                Item {
                    id: format!("output-limit-{percent}"),
                    text: format!("{percent}%"),
                    tooltip,
                    background: selected.then_some(crate::panels::ACCENT),
                    foreground: selected.then_some(crate::panels::ACCENT_TEXT),
                    left: Action::Send(
                        bound_command("output-limit", "sink", Some(device)).value(percent),
                    ),
                    ..Default::default()
                }
            })
            .collect(),
    )
}

fn volume_slider(channel: ChannelKind, device: &Device) -> Row {
    let value = device.volume;
    let label = match channel {
        ChannelKind::Output => "Output volume",
        ChannelKind::Input => "Input volume",
    };
    let mut command =
        Command::new(Service::Audio, "set-volume", channel.target_name()).value(value);
    if valid_peer_arg(&device.name) {
        command.input = device.name.clone();
    }
    Row::Slider {
        label: label.to_owned(),
        value,
        min: 0,
        max: device.volume_limit,
        command,
    }
}

fn cap_visible(mut devices: Vec<&Device>, max: usize) -> Vec<&Device> {
    if devices.len() <= max {
        return devices;
    }
    let default = devices.iter().copied().find(|d| d.is_default);
    devices.truncate(max);
    if let Some(default) = default
        && !devices.iter().any(|d| d.name == default.name)
        && let Some(last) = devices.last_mut()
    {
        *last = default;
    }
    devices
}

fn visible_outputs(state: &AudioState) -> Vec<&Device> {
    let devices: Vec<&Device> = state
        .outputs
        .iter()
        .filter(|device| device.available || device.is_default)
        .collect();
    cap_visible(devices, MAX_LISTED_DEVICES)
}

fn visible_inputs(state: &AudioState) -> Vec<&Device> {
    let devices: Vec<&Device> = state.inputs.iter().collect();
    cap_visible(devices, MAX_LISTED_DEVICES)
}

fn push_channel_rows(
    rows: &mut Vec<Row>,
    heading: &str,
    channel: ChannelKind,
    devices: &[&Device],
    default_device: Option<&Device>,
    empty_text: &str,
    unavailable_text: &str,
) {
    rows.push(Row::Heading(heading.to_owned()));
    let prefix = match channel {
        ChannelKind::Output => "output",
        ChannelKind::Input => "input",
    };
    let device_icon = channel_device_icon(channel);
    if devices.is_empty() {
        rows.push(Row::Buttons(vec![disabled_item(
            &format!("{prefix}-empty"),
            empty_text,
            empty_text,
            Some(device_icon),
        )]));
        return;
    }
    for (index, device) in devices.iter().enumerate() {
        rows.push(Row::Buttons(vec![device_button(prefix, index, device)]));
    }
    match default_device {
        Some(device) if device.available => {
            rows.push(volume_slider(channel, device));
            if channel == ChannelKind::Output && valid_peer_arg(&device.name) {
                rows.push(output_limits(device));
            }
            rows.push(Row::Buttons(vec![mute_button(channel, device)]));
        }
        Some(_) => {
            rows.push(Row::Buttons(vec![disabled_item(
                &format!("{prefix}-unavailable"),
                unavailable_text,
                unavailable_text,
                Some(device_icon),
            )]));
        }
        None => {
            rows.push(Row::Buttons(vec![disabled_item(
                &format!("{prefix}-no-default"),
                format!("No default {prefix}"),
                format!("Choose a {prefix} device above"),
                Some(device_icon),
            )]));
        }
    }
}

fn push_bluetooth_rows(rows: &mut Vec<Row>, cards: &[BtCard]) {
    if cards.is_empty() {
        return;
    }
    rows.push(Row::Separator);
    rows.push(Row::Heading("Bluetooth audio".to_owned()));
    for (card_index, card) in cards.iter().take(MAX_LISTED_CARDS).enumerate() {
        let active_description = card
            .active_profile
            .as_deref()
            .and_then(|active| {
                card.profiles
                    .iter()
                    .find(|profile| profile.name == active)
                    .map(|profile| profile.description.as_str())
            })
            .unwrap_or("Off");
        rows.push(Row::Text(format!(
            "{} · {}",
            one_line(&card.label, MAX_LABEL_CHARS),
            one_line(active_description, MAX_LABEL_CHARS)
        )));
        for (profile_index, profile) in card.profiles.iter().take(MAX_LISTED_PROFILES).enumerate() {
            let active = card.active_profile.as_deref() == Some(profile.name.as_str());
            let marker = if active {
                StatusMarker::Enabled
            } else {
                StatusMarker::Disabled
            };
            let unavailable = if profile.available {
                ""
            } else {
                " (unavailable)"
            };
            let text = format!(
                "{}{unavailable}",
                one_line(&profile.description, MAX_LABEL_CHARS)
            );
            let state_note = if active {
                "active profile"
            } else {
                "inactive profile"
            };
            let unavailable_note = if profile.available {
                ""
            } else {
                ", unavailable"
            };
            let left = if profile.available
                && valid_peer_arg(&card.name)
                && valid_peer_arg(&profile.name)
            {
                let mut command = Command::new(Service::Audio, "set-profile", card.name.clone());
                command.input = profile.name.clone();
                Action::Send(command)
            } else {
                Action::None
            };
            rows.push(Row::Buttons(vec![Item {
                id: format!("profile-{card_index}-{profile_index}"),
                text,
                tooltip: format!(
                    "{} · {} ({state_note}{unavailable_note})",
                    one_line(&card.label, 48),
                    one_line(&profile.description, MAX_TOOLTIP_CHARS)
                ),
                icon: Some(status_marker_icon(marker)),
                left,
                ..Default::default()
            }]));
        }
    }
}

fn build_panel(snapshot: &BackendSnapshot) -> Panel {
    let mut rows = Vec::new();
    if let Some(error) = &snapshot.error {
        rows.push(Row::Text(format!(
            "Audio error: {}",
            one_line(error, MAX_TOOLTIP_CHARS)
        )));
    }
    let settings_item = Item {
        id: "sound-settings".to_owned(),
        text: "Sound Settings".to_owned(),
        tooltip: "Open GNOME Sound Settings".to_owned(),
        icon: Some(Icon::Name("preferences-system-symbolic".to_owned())),
        left: Action::Send(Command::new(Service::Audio, "open-settings", "")),
        ..Default::default()
    };
    let Some(state) = snapshot.state.as_ref() else {
        if snapshot.error.is_none() {
            rows.push(Row::Text("Loading audio…".to_owned()));
        }
        rows.push(Row::Separator);
        rows.push(Row::Buttons(vec![settings_item]));
        return Panel {
            title: "Sound".to_owned(),
            radio: None,
            rows,
        };
    };
    let outputs = visible_outputs(state);
    push_channel_rows(
        &mut rows,
        "Output",
        ChannelKind::Output,
        &outputs,
        state.default_output(),
        "No output device",
        "Output unavailable",
    );
    let inputs = visible_inputs(state);
    push_channel_rows(
        &mut rows,
        "Input",
        ChannelKind::Input,
        &inputs,
        state.default_input(),
        "No input device",
        "Input unavailable",
    );
    push_bluetooth_rows(&mut rows, &state.cards);
    rows.push(Row::Separator);
    rows.push(Row::Buttons(vec![settings_item]));
    Panel {
        title: "Sound".to_owned(),
        radio: None,
        rows,
    }
}

fn build_view(snapshot: &BackendSnapshot, settings: &Settings) -> View {
    let mut view = View {
        error: snapshot.error.clone(),
        ..View::default()
    };
    view.item(build_sound_item(snapshot, settings));
    view.panels
        .insert(PANEL_ID.to_owned(), build_panel(snapshot));
    view
}

#[cfg(test)]
mod tests;
