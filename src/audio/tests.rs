use super::*;
use crate::model::Config;
use crate::panels::{StatusMarker, decode_status_marker};
use serde_json::{Value, json};
use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tempfile::TempDir;

const SINK_DEFAULT: &str = "alsa_output.speaker";
const SINK_BT: &str = "bluez_output.AA_BB_CC_DD_EE_FF.1";
const SOURCE_DEFAULT: &str = "alsa_input.mic";
const CARD_BT: &str = "bluez_card.AA_BB_CC_DD_EE_FF";

fn raw(pct: u32) -> u64 {
    (u64::from(pct) * 65536 + 50) / 100
}

fn sink_json(
    name: &str,
    label: &str,
    pct: u32,
    muted: bool,
    available: bool,
    bluetooth: bool,
) -> Value {
    let mut properties = json!({
        "node.nick": label,
        "device.description": label,
    });
    if bluetooth {
        properties["device.bus"] = json!("bluetooth");
    }
    json!({
        "index": 1,
        "name": name,
        "description": label,
        "properties": properties,
        "ports": [{"name": "output", "availability": if available { "available" } else { "not available" }}],
        "volume": {
            "front-left": {"value": raw(pct)},
            "front-right": {"value": raw(pct)}
        },
        "mute": muted
    })
}

fn source_json(name: &str, label: &str, pct: u32, muted: bool, available: bool) -> Value {
    json!({
        "index": 2,
        "name": name,
        "description": label,
        "properties": {"device.description": label},
        "ports": [{"name": "input", "availability": if available { "available" } else { "not available" }}],
        "volume": {"mono": {"value": raw(pct)}},
        "mute": muted
    })
}

fn card_json() -> Value {
    json!({
        "index": 5,
        "name": CARD_BT,
        "properties": {"device.bus": "bluetooth", "device.description": "Desk Headset"},
        "profiles": {
            "a2dp-sink": {"description": "High Fidelity Playback", "available": true},
            "headset-head-unit": {"description": "Headset Head Unit", "available": true},
            "off": {"description": "Off", "available": false}
        },
        "active_profile": "a2dp-sink"
    })
}

fn default_state() -> Value {
    json!({
        "default_sink": SINK_DEFAULT,
        "default_source": SOURCE_DEFAULT,
        "sinks": [
            sink_json(SINK_DEFAULT, "Speakers", 50, false, true, false),
            sink_json(SINK_BT, "Desk Headset", 70, false, true, true),
            sink_json("hdmi-unplugged", "HDMI", 30, false, false, false)
        ],
        "sources": [
            source_json(SOURCE_DEFAULT, "Microphone", 60, false, true),
            {
                "index": 9,
                "name": "alsa_output.speaker.monitor",
                "description": "Monitor of Speakers",
                "properties": {"device.class": "monitor"},
                "ports": [],
                "volume": {"mono": {"value": raw(100)}},
                "mute": false
            }
        ],
        "cards": [card_json()]
    })
}

const SCRIPT_TEMPLATE: &str = r##"#!/usr/bin/env python3
import json, os, pathlib, sys, time

ROOT = pathlib.Path(__ROOT__)
LOG = ROOT / "log"
STATE = ROOT / "state.json"
EVENTS = ROOT / "events.log"
STARTS = ROOT / "subscribe_starts"

def log_args(args):
    with LOG.open("a") as f:
        f.write(" ".join(args) + "\n")

def load():
    return json.loads(STATE.read_text())

def save(state):
    tmp = STATE.with_suffix(".tmp")
    tmp.write_text(json.dumps(state))
    os.replace(tmp, STATE)

def emit(line):
    with EVENTS.open("a") as f:
        f.write(line + "\n")

args = sys.argv[1:]
log_args(args)
if (ROOT / "fail").exists():
    print("connection failure", file=sys.stderr)
    sys.exit(1)
if args and args[0].startswith("--format="):
    args = args[1:]
if not args:
    sys.exit(2)
cmd = args[0]
try:
    if cmd.startswith("set-") and (ROOT / "fail-writes").exists():
        print("write failure", file=sys.stderr)
        sys.exit(1)
    if cmd in ("info", "list") and (ROOT / "fail-reads").exists():
        print("read failure", file=sys.stderr)
        sys.exit(1)
    if cmd in ("info", "list") and (ROOT / "hang-reads").exists():
        time.sleep(5)
    if cmd == "info":
        state = load()
        print(json.dumps({
            "default_sink_name": state.get("default_sink"),
            "default_source_name": state.get("default_source")
        }))
    elif cmd == "list":
        kind = args[1] if len(args) > 1 else ""
        if kind not in ("sinks", "sources", "cards"):
            sys.exit(2)
        state = load()
        print(json.dumps(state.get(kind, [])))
    elif cmd == "subscribe":
        with STARTS.open("a") as f:
            f.write("start\n")
        with (ROOT / "subscribe_pid").open("w") as f:
            f.write(str(os.getpid()))
        start = time.monotonic()
        pos = 0
        if EVENTS.exists():
            pos = len(EVENTS.read_text().splitlines())
        while True:
            if EVENTS.exists():
                lines = EVENTS.read_text().splitlines()
                if len(lines) > pos:
                    for line in lines[pos:]:
                        print(line, flush=True)
                    pos = len(lines)
            exit_after = ROOT / "subscribe_exit_after"
            if exit_after.exists():
                try:
                    delay = float(exit_after.read_text().strip())
                except ValueError:
                    delay = 0.0
                if time.monotonic() - start >= delay:
                    sys.exit(0)
            time.sleep(0.015)
    elif cmd in ("set-sink-volume", "set-source-volume"):
        state = load()
        key = "sinks" if cmd == "set-sink-volume" else "sources"
        default_key = "default_sink" if key == "sinks" else "default_source"
        target = args[1]
        pct = int(args[2].rstrip("%"))
        value = max(0, min(131072, (pct * 65536 + 50) // 100))
        for item in state.get(key, []):
            selected = item["name"] == target
            if key == "sinks" and target == "@DEFAULT_SINK@" and item["name"] == state.get(default_key):
                selected = True
            if key == "sources" and target == "@DEFAULT_SOURCE@" and item["name"] == state.get(default_key):
                selected = True
            if selected:
                for channel in item.get("volume", {}).values():
                    channel["value"] = value
        save(state)
        emit("Event 'change' on sink #1")
    elif cmd in ("set-sink-mute", "set-source-mute"):
        state = load()
        key = "sinks" if cmd == "set-sink-mute" else "sources"
        default_key = "default_sink" if key == "sinks" else "default_source"
        target = args[1]
        mode = args[2]
        for item in state.get(key, []):
            selected = item["name"] == target
            if key == "sinks" and target == "@DEFAULT_SINK@" and item["name"] == state.get(default_key):
                selected = True
            if key == "sources" and target == "@DEFAULT_SOURCE@" and item["name"] == state.get(default_key):
                selected = True
            if selected:
                item["mute"] = (not item.get("mute", False)) if mode == "toggle" else (mode == "1")
        save(state)
        emit("Event 'change' on sink #1")
    elif cmd in ("set-default-sink", "set-default-source"):
        state = load()
        key = "default_sink" if cmd == "set-default-sink" else "default_source"
        state[key] = args[1]
        save(state)
        emit("Event 'change' on server #0")
    elif cmd == "set-card-profile":
        state = load()
        for card in state.get("cards", []):
            if card["name"] == args[1]:
                card["active_profile"] = args[2]
        save(state)
        emit("Event 'change' on card #1")
    else:
        sys.exit(2)
except Exception as exc:
    print(str(exc), file=sys.stderr)
    sys.exit(1)
"##;

struct FakeEnv {
    dir: TempDir,
    program: PathBuf,
    home: PathBuf,
}

impl FakeEnv {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let program = root.join("fake-pactl");
        let home = root.join("home");
        std::fs::create_dir_all(home.join(".config/waybar")).unwrap();
        let root_json = serde_json::to_string(&root.to_string_lossy()).unwrap();
        let script = SCRIPT_TEMPLATE.replace("__ROOT__", &root_json);
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let env = Self { dir, program, home };
        env.set_state(&default_state());
        env
    }

    fn options(&self) -> AudioOptions {
        AudioOptions {
            program: self.program.to_string_lossy().into_owned(),
            home: Some(self.home.clone()),
        }
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn set_state(&self, state: &Value) {
        let tmp = self.root().join("state-test.tmp");
        std::fs::write(&tmp, serde_json::to_string(state).unwrap()).unwrap();
        std::fs::rename(tmp, self.root().join("state.json")).unwrap();
    }

    fn state(&self) -> Value {
        serde_json::from_str(&std::fs::read_to_string(self.root().join("state.json")).unwrap())
            .unwrap()
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.root().join("log")).unwrap_or_default()
    }

    fn log_count(&self, prefix: &str) -> usize {
        self.log()
            .lines()
            .filter(|line| line.starts_with(prefix))
            .count()
    }

    fn subscribe_starts(&self) -> usize {
        std::fs::read_to_string(self.root().join("subscribe_starts"))
            .unwrap_or_default()
            .lines()
            .count()
    }

    fn set_failing(&self, failing: bool) {
        let marker = self.root().join("fail");
        if failing {
            std::fs::write(marker, "1").unwrap();
        } else {
            let _ = std::fs::remove_file(marker);
        }
    }

    fn set_failing_writes(&self, failing: bool) {
        let marker = self.root().join("fail-writes");
        if failing {
            std::fs::write(marker, "1").unwrap();
        } else {
            let _ = std::fs::remove_file(marker);
        }
    }

    fn set_failing_reads(&self, failing: bool) {
        let marker = self.root().join("fail-reads");
        if failing {
            std::fs::write(marker, "1").unwrap();
        } else {
            let _ = std::fs::remove_file(marker);
        }
    }

    fn set_hanging_reads(&self, hanging: bool) {
        let marker = self.root().join("hang-reads");
        if hanging {
            std::fs::write(marker, "1").unwrap();
        } else {
            let _ = std::fs::remove_file(marker);
        }
    }

    fn push_event(&self, line: &str) {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.root().join("events.log"))
            .unwrap();
        writeln!(file, "{line}").unwrap();
        file.flush().unwrap();
    }

    fn subscribe_pid(&self) -> Option<u32> {
        std::fs::read_to_string(self.root().join("subscribe_pid"))
            .ok()
            .and_then(|text| text.trim().parse().ok())
    }

    fn first_log_line_containing(&self, needle: &str) -> Option<usize> {
        self.log().lines().position(|line| line.contains(needle))
    }

    fn set_subscribe_exit_after(&self, seconds: Option<f64>) {
        let marker = self.root().join("subscribe_exit_after");
        match seconds {
            Some(seconds) => std::fs::write(marker, seconds.to_string()).unwrap(),
            None => {
                let _ = std::fs::remove_file(marker);
            }
        }
    }

    fn install_sound_settings_script(&self) -> PathBuf {
        let marker = self.root().join("settings-marker");
        let script = self.home.join(".config/waybar/open-sound-settings.sh");
        let content = format!(
            "#!/bin/sh\necho opened > '{}'\n",
            marker.to_string_lossy().replace('\'', "'\\''")
        );
        std::fs::write(&script, content).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        marker
    }
}

struct Harness {
    env: FakeEnv,
    settings_tx: Option<watch::Sender<Settings>>,
    cmd_tx: Option<mpsc::Sender<Command>>,
    updates_rx: watch::Receiver<Arc<View>>,
    handle: Option<tokio::task::JoinHandle<()>>,
}

impl Harness {
    fn start(env: FakeEnv) -> Self {
        Self::start_with_settings(env, Settings::default())
    }

    fn start_with_settings(env: FakeEnv, settings: Settings) -> Self {
        let (settings_tx, settings_rx) = watch::channel(settings);
        let (updates_tx, updates_rx) = watch::channel(Arc::new(View::default()));
        let (cmd_tx, cmd_rx) = mpsc::channel(32);
        let mut ctx = Context {
            settings: settings_rx,
            updates: updates_tx,
            commands: cmd_rx,
        };
        let options = env.options();
        let handle = tokio::spawn(async move {
            run_with_options(&mut ctx, options).await;
        });
        Self {
            env,
            settings_tx: Some(settings_tx),
            cmd_tx: Some(cmd_tx),
            updates_rx,
            handle: Some(handle),
        }
    }

    async fn send(&self, command: Command) {
        self.cmd_tx
            .as_ref()
            .expect("command channel open")
            .send(command)
            .await
            .expect("service command receiver open");
    }

    async fn wait_view<F>(&mut self, predicate: F) -> View
    where
        F: Fn(&View) -> bool,
    {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        loop {
            let current = (**self.updates_rx.borrow_and_update()).clone();
            if predicate(&current) {
                return current;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                panic!("timed out waiting for published view");
            }
            match tokio::time::timeout(remaining, self.updates_rx.changed()).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => panic!("view updates channel closed"),
                Err(_) => panic!("timed out waiting for published view"),
            }
        }
    }

    fn drop_settings(&mut self) {
        self.settings_tx.take();
    }

    async fn wait_subscription_started(&self) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if self.env.subscribe_starts() > 0 && self.env.subscribe_pid().is_some() {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "subscription did not start"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
    }

    async fn close(mut self) -> FakeEnv {
        self.cmd_tx.take();
        if let Some(handle) = self.handle.take() {
            tokio::time::timeout(Duration::from_secs(3), handle)
                .await
                .expect("service did not exit on closed command channel")
                .expect("service task panicked");
        }
        self.env
    }

    async fn abort_run(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
            let _ = handle.await;
        }
    }
}

fn sound_item(view: &View) -> &Item {
    &view.items.get("sound").expect("sound item")[0]
}

fn sink_raw_volume(state: &Value, name: &str) -> Option<u64> {
    state["sinks"]
        .as_array()?
        .iter()
        .find(|item| item["name"].as_str() == Some(name))
        .and_then(|item| item["volume"]["front-left"]["value"].as_u64())
}

fn source_raw_volume(state: &Value, name: &str) -> Option<u64> {
    state["sources"].as_array()?.iter().find_map(|item| {
        (item["name"].as_str() == Some(name))
            .then(|| {
                item["volume"]
                    .as_object()?
                    .values()
                    .next()?
                    .get("value")?
                    .as_u64()
            })
            .flatten()
    })
}

fn set_sink_volume_in_state(state: &mut Value, name: &str, pct: u32) {
    if let Some(sinks) = state["sinks"].as_array_mut() {
        for item in sinks {
            if item["name"].as_str() == Some(name)
                && let Some(channels) = item["volume"].as_object_mut()
            {
                for channel in channels.values_mut() {
                    channel["value"] = json!(raw(pct));
                }
            }
        }
    }
}

fn process_running(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some((_, rest)) = stat.rsplit_once(')') else {
        return false;
    };
    rest.split_whitespace()
        .next()
        .is_some_and(|state| state != "Z")
}

fn audio_panel(view: &View) -> &Panel {
    view.panels.get("audio").expect("audio panel")
}

fn button_texts(panel: &Panel) -> Vec<String> {
    let mut texts = Vec::new();
    for row in &panel.rows {
        if let Row::Buttons(items) = row {
            for item in items {
                texts.push(item.text.clone());
            }
        }
    }
    texts
}

fn slider_value(panel: &Panel, label: &str) -> Option<i32> {
    panel.rows.iter().find_map(|row| match row {
        Row::Slider {
            label: row_label,
            value,
            ..
        } if row_label == label => Some(*value),
        _ => None,
    })
}

fn find_button<'a>(panel: &'a Panel, text_contains: &str) -> Option<&'a Item> {
    panel.rows.iter().find_map(|row| match row {
        Row::Buttons(items) => items.iter().find(|item| item.text.contains(text_contains)),
        _ => None,
    })
}

#[test]
fn run_future_is_send() {
    let (_settings_tx, settings_rx) = watch::channel(Settings::default());
    let (updates_tx, _updates_rx) = watch::channel(Arc::new(View::default()));
    let (_cmd_tx, cmd_rx) = mpsc::channel(1);
    let ctx = Context {
        settings: settings_rx,
        updates: updates_tx,
        commands: cmd_rx,
    };
    let future = run(ctx);
    fn assert_send<T: Send>(_: &T) {}
    assert_send(&future);
    drop(future);
}

#[test]
fn view_renders_bar_and_panel_with_disabled_states() {
    let outputs = pactl::parse_devices_json(
        &json!([
            sink_json(SINK_DEFAULT, "Speakers", 50, false, true, false),
            sink_json(SINK_BT, "Desk Headset", 70, false, true, true),
            sink_json("hdmi-unplugged", "HDMI", 30, false, false, false)
        ])
        .to_string(),
        pactl::ChannelKind::Output,
        Some(SINK_DEFAULT),
    )
    .unwrap();
    let inputs = pactl::parse_devices_json(
        &json!([source_json(SOURCE_DEFAULT, "Microphone", 60, false, true)]).to_string(),
        pactl::ChannelKind::Input,
        Some(SOURCE_DEFAULT),
    )
    .unwrap();
    let cards = pactl::parse_cards_json(&json!([card_json()]).to_string()).unwrap();
    let snapshot = BackendSnapshot {
        state: Some(AudioState {
            outputs,
            inputs,
            cards,
        }),
        error: None,
    };
    let view = build_view(&snapshot, &Settings::default());
    assert_eq!(view.items.len(), 1);
    assert_eq!(view.panels.len(), 1);
    assert!(view.error.is_none());
    let item = sound_item(&view);
    assert_eq!(item.id, "sound");
    assert_eq!(item.text, "50");
    assert_eq!(item.detail, "50% \u{b7} Speakers");
    assert!(item.indicator.is_none());
    assert!(item.icon == Some(Icon::Name("audio-volume-medium-symbolic".to_owned())));
    assert!(item.left == Action::Panel("audio".to_owned()));
    match &item.right {
        Action::Send(command) => {
            assert_eq!(command.service, Service::Audio);
            assert_eq!(command.verb, "mute");
            assert_eq!(command.target, "sink");
            assert_eq!(command.input, SINK_DEFAULT);
        }
        _ => panic!("unexpected right action"),
    }
    match &item.middle {
        Action::Send(command) => assert_eq!(command.verb, "open-settings"),
        _ => panic!("unexpected middle action"),
    }
    match &item.up {
        Action::Send(command) => {
            assert_eq!((command.verb.as_str(), command.value), ("adjust", 5));
            assert_eq!(command.input, SINK_DEFAULT);
        }
        _ => panic!("unexpected up action"),
    }
    match &item.down {
        Action::Send(command) => {
            assert_eq!((command.verb.as_str(), command.value), ("adjust", -5));
            assert_eq!(command.input, SINK_DEFAULT);
        }
        _ => panic!("unexpected down action"),
    }

    let panel = audio_panel(&view);
    assert_eq!(panel.title, "Sound");
    assert_eq!(slider_value(panel, "Output volume"), Some(50));
    assert_eq!(slider_value(panel, "Input volume"), Some(60));
    let texts = button_texts(panel);
    assert!(texts.iter().any(|text| text == "Speakers"));
    assert!(texts.iter().any(|text| text == "Desk Headset"));
    assert!(!texts.iter().any(|text| text.contains("HDMI")));
    assert!(texts.iter().any(|text| text == "Mute output"));
    assert!(texts.iter().any(|text| text == "Mute input"));
    assert!(texts.iter().any(|text| text == "High Fidelity Playback"));
    assert!(texts.iter().any(|text| text == "Off (unavailable)"));
    assert!(texts.iter().any(|text| text == "Sound Settings"));
    assert!(
        texts
            .iter()
            .all(|text| !text.chars().any(|ch| matches!(ch, '●' | '○')))
    );

    let speakers = find_button(panel, "Speakers").unwrap();
    assert_eq!(
        decode_status_marker(speakers.icon.as_ref().unwrap()),
        Some(StatusMarker::Enabled)
    );
    assert!(speakers.tooltip.contains("default device"));
    let headset = find_button(panel, "Desk Headset").unwrap();
    assert_eq!(
        decode_status_marker(headset.icon.as_ref().unwrap()),
        Some(StatusMarker::Disabled)
    );
    assert!(headset.tooltip.contains("not default device"));
    assert!(headset.tooltip.contains("Bluetooth"));

    let off = find_button(panel, "Off (unavailable)").unwrap();
    assert!(off.left == Action::None);
    assert_eq!(
        decode_status_marker(off.icon.as_ref().unwrap()),
        Some(StatusMarker::Disabled)
    );
    assert!(off.tooltip.contains("inactive profile"));
    assert!(off.tooltip.contains("unavailable"));
    assert_eq!(
        crate::panels::accessible_description(off).as_deref(),
        Some("Desk Headset · Off (inactive profile, unavailable). Disabled")
    );
    let headset_profile = find_button(panel, "Headset Head Unit").unwrap();
    assert_eq!(
        decode_status_marker(headset_profile.icon.as_ref().unwrap()),
        Some(StatusMarker::Disabled)
    );
    assert!(headset_profile.tooltip.contains("inactive profile"));
    assert_eq!(
        crate::panels::accessible_description(headset_profile).as_deref(),
        Some("Desk Headset · Headset Head Unit (inactive profile)")
    );
    let a2dp = find_button(panel, "High Fidelity Playback").unwrap();
    assert_eq!(
        decode_status_marker(a2dp.icon.as_ref().unwrap()),
        Some(StatusMarker::Enabled)
    );
    assert!(a2dp.tooltip.contains("active profile"));
    assert_eq!(
        crate::panels::accessible_description(a2dp).as_deref(),
        Some("Desk Headset · High Fidelity Playback (active profile)")
    );
    match &a2dp.left {
        Action::Send(command) => {
            assert_eq!(command.verb, "set-profile");
            assert_eq!(command.target, CARD_BT);
            assert_eq!(command.input, "a2dp-sink");
        }
        _ => panic!("unexpected profile action"),
    }
    let slider_command = panel
        .rows
        .iter()
        .find_map(|row| match row {
            Row::Slider { label, command, .. } if label == "Output volume" => Some(command),
            _ => None,
        })
        .unwrap();
    assert_eq!(slider_command.verb, "set-volume");
    assert_eq!(slider_command.target, "sink");
    assert_eq!(slider_command.input, SINK_DEFAULT);
    let mute_output = find_button(panel, "Mute output").unwrap();
    assert!(mute_output.icon == Some(Icon::Name("audio-volume-muted-symbolic".to_owned())));
    match &mute_output.left {
        Action::Send(command) => {
            assert_eq!(command.verb, "set-mute");
            assert_eq!(command.value, 1);
            assert_eq!(command.input, SINK_DEFAULT);
        }
        _ => panic!("unexpected mute action"),
    }
    let mute_input = find_button(panel, "Mute input").unwrap();
    assert!(
        mute_input.icon
            == Some(Icon::Name(
                "microphone-sensitivity-muted-symbolic".to_owned()
            ))
    );
    let settings_button = find_button(panel, "Sound Settings").unwrap();
    assert!(settings_button.icon == Some(Icon::Name("preferences-system-symbolic".to_owned())));

    let mut config = Config::default();
    config
        .icons
        .insert("sound".to_owned(), "custom-sound".to_owned());
    let custom = build_view(
        &snapshot,
        &Settings {
            panel_epoch: 0,
            config: Arc::new(config),
            panel: Some("audio".to_owned()),
        },
    );
    assert!(sound_item(&custom).icon == Some(Icon::Name("custom-sound".to_owned())));

    let muted_snapshot = {
        let mut snapshot = snapshot.clone();
        snapshot.state.as_mut().unwrap().outputs[0].muted = true;
        snapshot.error = Some("audio command failed".to_owned());
        snapshot
    };
    let muted_view = build_view(&muted_snapshot, &Settings::default());
    assert!(
        sound_item(&muted_view).icon == Some(Icon::Name("audio-volume-muted-symbolic".to_owned()))
    );
    assert_eq!(sound_item(&muted_view).detail, "Muted \u{b7} Speakers");
    assert_eq!(muted_view.error.as_deref(), Some("audio command failed"));
    let muted_texts = button_texts(audio_panel(&muted_view));
    assert!(muted_texts.iter().any(|text| text == "Unmute output"));
    let unmute_output = find_button(audio_panel(&muted_view), "Unmute output").unwrap();
    assert!(unmute_output.icon == Some(Icon::Name("audio-volume-high-symbolic".to_owned())));
    match &unmute_output.left {
        Action::Send(command) => {
            assert_eq!(command.verb, "set-mute");
            assert_eq!(command.value, 0);
            assert_eq!(command.input, SINK_DEFAULT);
        }
        _ => panic!("unexpected unmute action"),
    }

    let muted_input_snapshot = {
        let mut snapshot = snapshot.clone();
        snapshot.state.as_mut().unwrap().inputs[0].muted = true;
        snapshot
    };
    let muted_input_view = build_view(&muted_input_snapshot, &Settings::default());
    let unmute_input = find_button(audio_panel(&muted_input_view), "Unmute input").unwrap();
    assert!(
        unmute_input.icon
            == Some(Icon::Name(
                "microphone-sensitivity-high-symbolic".to_owned()
            ))
    );
}

#[test]
fn view_shows_unavailable_inputs_honestly() {
    let outputs = pactl::parse_devices_json(
        &json!([sink_json(SINK_DEFAULT, "Speakers", 50, false, true, false)]).to_string(),
        pactl::ChannelKind::Output,
        Some(SINK_DEFAULT),
    )
    .unwrap();

    let no_inputs = BackendSnapshot {
        state: Some(AudioState {
            outputs: outputs.clone(),
            inputs: Vec::new(),
            cards: Vec::new(),
        }),
        error: None,
    };
    let view = build_view(&no_inputs, &Settings::default());
    let panel = audio_panel(&view);
    let empty = find_button(panel, "No input device").unwrap();
    assert!(empty.left == Action::None);
    assert!(empty.icon == Some(Icon::Name("audio-input-microphone-symbolic".to_owned())));
    assert_eq!(slider_value(panel, "Input volume"), None);

    let unavailable_inputs = pactl::parse_devices_json(
        &json!([source_json(SOURCE_DEFAULT, "Microphone", 60, false, false)]).to_string(),
        pactl::ChannelKind::Input,
        Some(SOURCE_DEFAULT),
    )
    .unwrap();
    let unavailable = BackendSnapshot {
        state: Some(AudioState {
            outputs,
            inputs: unavailable_inputs,
            cards: Vec::new(),
        }),
        error: None,
    };
    let view = build_view(&unavailable, &Settings::default());
    let panel = audio_panel(&view);
    let microphone = find_button(panel, "Microphone").unwrap();
    assert!(microphone.text.contains("(unavailable)"));
    assert!(microphone.left == Action::None);
    assert_eq!(
        crate::panels::accessible_description(microphone).as_deref(),
        Some("Microphone (default device, unavailable). Disabled")
    );
    let unavailable_button = find_button(panel, "Input unavailable").unwrap();
    assert!(unavailable_button.left == Action::None);
    assert!(
        unavailable_button.icon == Some(Icon::Name("audio-input-microphone-symbolic".to_owned()))
    );
    assert_eq!(
        decode_status_marker(microphone.icon.as_ref().unwrap()),
        Some(StatusMarker::Enabled)
    );
    assert_eq!(slider_value(panel, "Input volume"), None);
}

#[test]
fn translates_commands_safely() {
    assert_eq!(
        translate_command(&Command::new(Service::Network, "mute", "sink")),
        None
    );
    assert_eq!(
        translate_command(&Command::new(Service::Audio, "resume", "")),
        Some(BackendCmd::Resume)
    );
    assert_eq!(
        translate_command(&Command::new(Service::Audio, "refresh", "")),
        Some(BackendCmd::Refresh)
    );
    assert_eq!(
        translate_command(&Command::new(Service::Audio, "set-volume", "sink").value(240)),
        Some(BackendCmd::Write(WriteOp::SetVolume {
            channel: ChannelKind::Output,
            value: 200,
            device: None
        }))
    );
    assert_eq!(
        translate_command(&Command::new(Service::Audio, "volume", "source").value(-3)),
        Some(BackendCmd::Write(WriteOp::SetVolume {
            channel: ChannelKind::Input,
            value: 0,
            device: None
        }))
    );
    assert_eq!(
        translate_command(&Command::new(Service::Audio, "adjust", "sink")),
        Some(BackendCmd::Write(WriteOp::Adjust {
            channel: ChannelKind::Output,
            delta: 5,
            device: None
        }))
    );
    assert_eq!(
        translate_command(&Command::new(Service::Audio, "adjust", "input").value(-7)),
        Some(BackendCmd::Write(WriteOp::Adjust {
            channel: ChannelKind::Input,
            delta: -7,
            device: None
        }))
    );
    assert_eq!(
        translate_command(&Command::new(Service::Audio, "volume-up", "sink")),
        Some(BackendCmd::Write(WriteOp::Adjust {
            channel: ChannelKind::Output,
            delta: 5,
            device: None
        }))
    );
    assert_eq!(
        translate_command(&Command::new(Service::Audio, "volume-down", "source").value(3)),
        Some(BackendCmd::Write(WriteOp::Adjust {
            channel: ChannelKind::Input,
            delta: -3,
            device: None
        }))
    );
    assert_eq!(
        translate_command(&Command::new(Service::Audio, "mute", "sink")),
        Some(BackendCmd::Write(WriteOp::ToggleMute {
            channel: ChannelKind::Output,
            device: None
        }))
    );
    assert_eq!(
        translate_command(&Command::new(Service::Audio, "set-mute", "source").value(1)),
        Some(BackendCmd::Write(WriteOp::SetMute {
            channel: ChannelKind::Input,
            muted: true,
            device: None
        }))
    );
    let mut bound_volume = Command::new(Service::Audio, "set-volume", "sink").value(42);
    bound_volume.input = SINK_DEFAULT.to_owned();
    assert_eq!(
        translate_command(&bound_volume),
        Some(BackendCmd::Write(WriteOp::SetVolume {
            channel: ChannelKind::Output,
            value: 42,
            device: Some(SINK_DEFAULT.to_owned())
        }))
    );
    let mut bound_mute = Command::new(Service::Audio, "mute", "sink");
    bound_mute.input = SINK_DEFAULT.to_owned();
    assert_eq!(
        translate_command(&bound_mute),
        Some(BackendCmd::Write(WriteOp::ToggleMute {
            channel: ChannelKind::Output,
            device: Some(SINK_DEFAULT.to_owned())
        }))
    );
    let mut bad_device = Command::new(Service::Audio, "set-volume", "sink").value(10);
    bad_device.input = "-bad".to_owned();
    assert_eq!(translate_command(&bad_device), None);

    assert_eq!(
        translate_command(&Command::new(Service::Audio, "set-default-sink", SINK_BT)),
        Some(BackendCmd::Write(WriteOp::SetDefault {
            channel: ChannelKind::Output,
            device: SINK_BT.to_owned()
        }))
    );
    assert_eq!(
        translate_command(&Command::new(
            Service::Audio,
            "set-default-source",
            SOURCE_DEFAULT
        )),
        Some(BackendCmd::Write(WriteOp::SetDefault {
            channel: ChannelKind::Input,
            device: SOURCE_DEFAULT.to_owned()
        }))
    );
    let mut generic = Command::new(Service::Audio, "set-default", SINK_BT);
    generic.input = "sink".to_owned();
    assert_eq!(
        translate_command(&generic),
        Some(BackendCmd::Write(WriteOp::SetDefault {
            channel: ChannelKind::Output,
            device: SINK_BT.to_owned()
        }))
    );
    assert_eq!(
        translate_command(&Command::new(Service::Audio, "set-default-sink", "-evil")),
        None
    );
    assert_eq!(
        translate_command(&Command::new(Service::Audio, "set-default-sink", "")),
        None
    );
    assert_eq!(
        translate_command(&Command::new(
            Service::Audio,
            "set-default-sink",
            "bad\0name"
        )),
        None
    );
    let mut profile = Command::new(Service::Audio, "set-profile", CARD_BT);
    profile.input = "headset-head-unit".to_owned();
    assert_eq!(
        translate_command(&profile),
        Some(BackendCmd::Write(WriteOp::SetProfile {
            card: CARD_BT.to_owned(),
            profile: "headset-head-unit".to_owned()
        }))
    );
    let mut missing_profile = Command::new(Service::Audio, "set-profile", CARD_BT);
    missing_profile.input.clear();
    assert_eq!(translate_command(&missing_profile), None);
    assert_eq!(
        translate_command(&Command::new(Service::Audio, "open-settings", "")),
        Some(BackendCmd::Write(WriteOp::OpenSettings))
    );
    assert_eq!(
        translate_command(&Command::new(Service::Audio, "unknown", "")),
        None
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn starts_and_publishes_state_from_fake_pactl() {
    let mut harness = Harness::start(FakeEnv::new());
    let view = harness
        .wait_view(|view| {
            view.items
                .get("sound")
                .is_some_and(|items| items[0].text == "50")
        })
        .await;
    assert_eq!(view.items.len(), 1);
    assert!(view.items.contains_key("sound"));
    assert_eq!(view.panels.len(), 1);
    assert!(view.panels.contains_key("audio"));
    assert!(view.screens.is_empty());
    assert!(view.error.is_none());
    let panel = audio_panel(&view);
    let texts = button_texts(panel);
    assert!(texts.iter().any(|text| text.contains("Speakers")));
    assert!(texts.iter().any(|text| text.contains("Desk Headset")));
    assert!(!texts.iter().any(|text| text.contains("HDMI")));
    assert!(!texts.iter().any(|text| text.contains("Monitor")));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while harness.env.subscribe_starts() == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "subscription did not start"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(harness.env.log().contains("--format=json info"));
    harness.close().await;
}

fn limit_command(view: &View, percent: i32) -> Command {
    let button = find_button(audio_panel(view), &format!("{percent}%")).unwrap();
    let Action::Send(command) = &button.left else {
        panic!("missing limit action")
    };
    assert_eq!(command.verb, "output-limit");
    assert_eq!(command.value, percent);
    command.clone()
}

fn has_output_limit(view: &View, limit: i32) -> bool {
    view.panels.get("audio").is_some_and(|panel| {
        panel.rows.iter().any(|row| {
            matches!(row, Row::Slider { label, max, .. } if label == "Output volume" && *max == limit)
        })
    })
}

#[tokio::test]
async fn output_limits_extend_slider_and_wheel_without_raising_volume_or_boosting_mic() {
    let mut harness = Harness::start(FakeEnv::new());
    let initial = harness.wait_view(|view| has_output_limit(view, 100)).await;
    assert!(
        find_button(audio_panel(&initial), "100%")
            .unwrap()
            .background
            .is_some()
    );
    let enable = limit_command(&initial, 150);
    assert_eq!(enable.input, SINK_DEFAULT);
    harness.send(enable).await;
    let extended = harness.wait_view(|view| has_output_limit(view, 150)).await;
    assert_eq!(sound_item(&extended).text, "50");
    assert_eq!(harness.env.log_count("set-sink-volume"), 0);
    assert!(
        find_button(audio_panel(&extended), "150%")
            .unwrap()
            .background
            .is_some()
    );
    assert!(
        audio_panel(&extended).rows.iter().any(
            |row| matches!(row, Row::Slider { label, max: 100, .. } if label == "Input volume")
        )
    );
    let slider = audio_panel(&extended)
        .rows
        .iter()
        .find_map(|row| match row {
            Row::Slider { command, .. } if command.target == "sink" => Some(command.clone()),
            _ => None,
        })
        .unwrap();
    harness.send(slider.clone().value(145)).await;
    let Action::Send(up) = &sound_item(&extended).up else {
        panic!()
    };
    for _ in 0..3 {
        harness.send(up.clone()).await;
    }
    let boosted = harness.wait_view(|v| sound_item(v).text == "150").await;
    assert!(sound_item(&boosted).tooltip.contains("150%"));
    assert!(sound_item(&boosted).detail.starts_with("150%"));
    assert_eq!(
        slider_value(audio_panel(&boosted), "Output volume"),
        Some(150)
    );
    harness.send(limit_command(&boosted, 200)).await;
    let full = harness.wait_view(|view| has_output_limit(view, 200)).await;
    assert_eq!(sound_item(&full).text, "150");
    harness.send(slider.value(210)).await;
    harness
        .send(Command::new(Service::Audio, "set-volume", "source").value(180))
        .await;
    let env = harness.close().await;
    assert_eq!(sink_raw_volume(&env.state(), SINK_DEFAULT), Some(raw(200)));
    assert_eq!(
        source_raw_volume(&env.state(), SOURCE_DEFAULT),
        Some(raw(100))
    );
}

#[tokio::test]
async fn lowering_output_limit_caps_pending_and_confirmed_writes() {
    let mut harness = Harness::start(FakeEnv::new());
    let initial = harness.wait_view(|v| has_output_limit(v, 100)).await;
    harness.send(limit_command(&initial, 200)).await;
    harness.wait_view(|v| has_output_limit(v, 200)).await;
    harness
        .send(Command::new(Service::Audio, "set-volume", "sink").value(185))
        .await;
    harness.send(limit_command(&initial, 150)).await;
    harness
        .wait_view(|v| has_output_limit(v, 150) && sound_item(v).text == "150")
        .await;
    tokio::time::timeout(Duration::from_secs(3), async {
        while sink_raw_volume(&harness.env.state(), SINK_DEFAULT) != Some(raw(150)) {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
    assert!(!harness.env.log().contains("185%"));
    harness.send(limit_command(&initial, 100)).await;
    harness
        .wait_view(|v| has_output_limit(v, 100) && sound_item(v).text == "100")
        .await;
    let env = harness.close().await;
    assert_eq!(sink_raw_volume(&env.state(), SINK_DEFAULT), Some(raw(100)));
}

#[tokio::test]
async fn external_boost_is_reported_and_lower_limit_checks_current_level() {
    let env = FakeEnv::new();
    let mut state = env.state();
    set_sink_volume_in_state(&mut state, SINK_DEFAULT, 140);
    env.set_state(&state);
    let mut harness = Harness::start(env);
    let initial = harness.wait_view(|v| has_output_limit(v, 100)).await;
    assert_eq!(sound_item(&initial).text, "140");
    let Action::Send(up) = &sound_item(&initial).up else {
        panic!()
    };
    harness.send(up.clone()).await;
    harness.send(limit_command(&initial, 150)).await;
    let extended = harness.wait_view(|v| has_output_limit(v, 150)).await;
    assert_eq!(sound_item(&extended).text, "140");
    // The mixer changes before its next subscription notification.
    set_sink_volume_in_state(&mut state, SINK_DEFAULT, 35);
    harness.env.set_state(&state);
    harness.send(limit_command(&extended, 100)).await;
    harness
        .wait_view(|v| has_output_limit(v, 100) && sound_item(v).text == "35")
        .await;
    let env = harness.close().await;
    assert_eq!(env.log_count("set-sink-volume"), 0);
}

#[tokio::test]
async fn boost_is_bound_to_the_selected_output_and_survives_refresh() {
    let mut harness = Harness::start(FakeEnv::new());
    let initial = harness.wait_view(|v| has_output_limit(v, 100)).await;
    let mut invalid = limit_command(&initial, 150);
    invalid.value = 199;
    assert!(translate_command(&invalid).is_none());
    invalid.value = 150;
    invalid.target = "source".into();
    assert!(translate_command(&invalid).is_none());
    harness.send(limit_command(&initial, 150)).await;
    harness
        .send(Command::new(Service::Audio, "set-default-sink", SINK_BT))
        .await;
    let bt = harness
        .wait_view(|v| has_output_limit(v, 100) && sound_item(v).text == "70")
        .await;
    assert_eq!(limit_command(&bt, 200).input, SINK_BT);
    harness.send(limit_command(&initial, 200)).await; // stale button
    harness
        .send(Command::new(Service::Audio, "set-volume", "sink").value(180))
        .await;
    harness
        .send(Command::new(
            Service::Audio,
            "set-default-sink",
            SINK_DEFAULT,
        ))
        .await;
    harness
        .wait_view(|v| has_output_limit(v, 150) && sound_item(v).text == "50")
        .await;
    let env = harness.close().await;
    assert_eq!(sink_raw_volume(&env.state(), SINK_BT), Some(raw(100)));
    assert_eq!(sink_raw_volume(&env.state(), SINK_DEFAULT), Some(raw(50)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slider_commands_coalesce_and_confirm_state() {
    let mut harness = Harness::start(FakeEnv::new());
    harness
        .wait_view(|view| {
            view.items
                .get("sound")
                .is_some_and(|items| items[0].text == "50")
        })
        .await;

    for value in [10, 30, 55, 80, 100] {
        harness
            .send(Command::new(Service::Audio, "set-volume", "sink").value(value))
            .await;
    }
    let optimistic = harness
        .wait_view(|view| {
            view.items
                .get("sound")
                .is_some_and(|items| items[0].text == "100")
        })
        .await;
    assert_eq!(
        slider_value(audio_panel(&optimistic), "Output volume"),
        Some(100)
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if harness
            .env
            .log()
            .contains("set-sink-volume alsa_output.speaker 100%")
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "volume write not sent"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(harness.env.log_count("set-sink-volume"), 1);
    assert_eq!(
        harness.env.state()["sinks"][0]["volume"]["front-left"]["value"],
        raw(100)
    );
    let confirmed = harness
        .wait_view(|view| {
            view.items
                .get("sound")
                .is_some_and(|items| items[0].text == "100")
                && view.error.is_none()
        })
        .await;
    assert_eq!(
        slider_value(audio_panel(&confirmed), "Output volume"),
        Some(100)
    );

    harness
        .send(Command::new(Service::Audio, "set-volume", "source").value(25))
        .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if harness
            .env
            .log()
            .contains("set-source-volume alsa_input.mic 25%")
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "source write not sent"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let confirmed = harness
        .wait_view(|view| slider_value(audio_panel(view), "Input volume") == Some(25))
        .await;
    assert_eq!(
        slider_value(audio_panel(&confirmed), "Input volume"),
        Some(25)
    );
    harness.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scroll_adjustments_accumulate_and_coalesce() {
    let mut harness = Harness::start(FakeEnv::new());
    harness
        .wait_view(|view| {
            view.items
                .get("sound")
                .is_some_and(|items| items[0].text == "50")
        })
        .await;

    for _ in 0..3 {
        harness
            .send(Command::new(Service::Audio, "adjust", "sink").value(5))
            .await;
    }
    let view = harness
        .wait_view(|view| {
            view.items
                .get("sound")
                .is_some_and(|items| items[0].text == "65")
        })
        .await;
    assert_eq!(sound_item(&view).text, "65");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if harness
            .env
            .log()
            .contains("set-sink-volume alsa_output.speaker 65%")
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "adjust write not sent"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(harness.env.log_count("set-sink-volume"), 1);
    let confirmed = harness
        .wait_view(|view| {
            view.items
                .get("sound")
                .is_some_and(|items| items[0].text == "65")
                && view.error.is_none()
        })
        .await;
    assert_eq!(sound_item(&confirmed).text, "65");
    harness.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mute_default_and_profile_commands_update_view() {
    let mut harness = Harness::start(FakeEnv::new());
    harness
        .wait_view(|view| {
            view.items
                .get("sound")
                .is_some_and(|items| items[0].text == "50")
        })
        .await;

    harness
        .send(Command::new(Service::Audio, "mute", "sink"))
        .await;
    let muted = harness
        .wait_view(|view| {
            audio_panel(view)
                .rows
                .iter()
                .any(|row| matches!(row, Row::Buttons(items) if items.iter().any(|item| item.text == "Unmute output")))
        })
        .await;
    assert!(sound_item(&muted).icon == Some(Icon::Name("audio-volume-muted-symbolic".to_owned())));
    assert_eq!(
        harness
            .env
            .log_count("set-sink-mute alsa_output.speaker toggle"),
        1
    );
    assert_eq!(harness.env.state()["sinks"][0]["mute"], true);

    harness
        .send(Command::new(Service::Audio, "set-mute", "source").value(1))
        .await;
    harness
        .wait_view(|view| {
            audio_panel(view)
                .rows
                .iter()
                .any(|row| matches!(row, Row::Buttons(items) if items.iter().any(|item| item.text == "Unmute input")))
        })
        .await;
    assert_eq!(harness.env.log_count("set-source-mute alsa_input.mic 1"), 1);

    harness
        .send(Command::new(Service::Audio, "set-default-sink", SINK_BT))
        .await;
    let bluetooth = harness
        .wait_view(|view| {
            view.items.get("sound").is_some_and(|items| {
                items[0].icon == Some(Icon::Name("audio-headphones-symbolic".to_owned()))
                    && items[0].text == "70"
            })
        })
        .await;
    assert_eq!(sound_item(&bluetooth).text, "70");
    assert_eq!(
        harness
            .env
            .log_count(&format!("set-default-sink {SINK_BT}")),
        1
    );
    assert_eq!(harness.env.state()["default_sink"], SINK_BT);

    let mut profile = Command::new(Service::Audio, "set-profile", CARD_BT);
    profile.input = "headset-head-unit".to_owned();
    harness.send(profile).await;
    let profile_view = harness
        .wait_view(|view| {
            audio_panel(view)
                .rows
                .iter()
                .any(|row| matches!(row, Row::Text(text) if text.contains("Headset Head Unit")))
        })
        .await;
    let active = find_button(audio_panel(&profile_view), "Headset Head Unit").unwrap();
    assert_eq!(
        decode_status_marker(active.icon.as_ref().unwrap()),
        Some(StatusMarker::Enabled)
    );
    assert!(active.tooltip.contains("active profile"));
    let previously_active =
        find_button(audio_panel(&profile_view), "High Fidelity Playback").unwrap();
    assert_eq!(
        decode_status_marker(previously_active.icon.as_ref().unwrap()),
        Some(StatusMarker::Disabled)
    );
    assert!(previously_active.tooltip.contains("inactive profile"));
    match &active.left {
        Action::Send(command) => assert_eq!(command.input, "headset-head-unit"),
        _ => panic!("unexpected active profile action"),
    }
    assert_eq!(
        harness
            .env
            .log_count(&format!("set-card-profile {CARD_BT} headset-head-unit")),
        1
    );
    assert_eq!(
        harness.env.state()["cards"][0]["active_profile"],
        "headset-head-unit"
    );
    harness.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_are_watched_independently_and_survive_sender_close() {
    let mut harness = Harness::start(FakeEnv::new());
    harness
        .wait_view(|view| {
            view.items
                .get("sound")
                .is_some_and(|items| items[0].text == "50")
        })
        .await;

    let mut config = Config::default();
    config
        .icons
        .insert("sound".to_owned(), "custom-sound".to_owned());
    harness
        .settings_tx
        .as_ref()
        .unwrap()
        .send(Settings {
            panel_epoch: 0,
            config: Arc::new(config),
            panel: Some("audio".to_owned()),
        })
        .unwrap();
    harness
        .wait_view(|view| {
            view.items
                .get("sound")
                .is_some_and(|items| items[0].icon == Some(Icon::Name("custom-sound".to_owned())))
        })
        .await;

    harness.drop_settings();
    harness
        .send(Command::new(Service::Audio, "set-volume", "sink").value(77))
        .await;
    let view = harness
        .wait_view(|view| sound_item(view).text == "77")
        .await;
    assert_eq!(sound_item(&view).text, "77");
    harness.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_refreshes_state_and_restarts_subscription() {
    let mut harness = Harness::start(FakeEnv::new());
    harness
        .wait_view(|view| {
            view.items
                .get("sound")
                .is_some_and(|items| items[0].text == "50")
        })
        .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while harness.env.subscribe_starts() == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "subscription did not start"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let starts_before = harness.env.subscribe_starts();

    let mut state = harness.env.state();
    let raw_33 = (33 * 65536 + 50) / 100;
    for channel in state["sinks"][0]["volume"]
        .as_object_mut()
        .unwrap()
        .values_mut()
    {
        channel["value"] = json!(raw_33);
    }
    harness.env.set_state(&state);
    assert_eq!(sound_item(&harness.wait_view(|_| true).await).text, "50");

    harness
        .send(Command::new(Service::Audio, "resume", ""))
        .await;
    let view = harness
        .wait_view(|view| {
            view.items
                .get("sound")
                .is_some_and(|items| items[0].text == "33")
        })
        .await;
    assert_eq!(sound_item(&view).text, "33");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while harness.env.subscribe_starts() <= starts_before {
        assert!(
            tokio::time::Instant::now() < deadline,
            "subscription was not restarted on resume"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    harness.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscription_reconnects_after_exit() {
    let env = FakeEnv::new();
    env.set_subscribe_exit_after(Some(0.02));
    let mut harness = Harness::start(env);
    harness
        .wait_view(|view| {
            view.items
                .get("sound")
                .is_some_and(|items| items[0].text == "50")
        })
        .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while harness.env.subscribe_starts() < 2 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "subscription did not reconnect"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    harness.env.set_subscribe_exit_after(None);
    let view = harness
        .wait_view(|view| view.error.is_none() && sound_item(view).text == "50")
        .await;
    assert_eq!(sound_item(&view).text, "50");
    harness.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backend_errors_are_reported_and_recover() {
    let env = FakeEnv::new();
    env.set_failing(true);
    let mut harness = Harness::start(env);
    let failed = harness
        .wait_view(|view| view.error.is_some() && view.items.contains_key("sound"))
        .await;
    assert_eq!(sound_item(&failed).text, "\u{2014}");
    let error = failed.error.unwrap();
    assert!(error.contains("pactl"), "unexpected error: {error}");
    assert!(error.len() < 200);

    harness.env.set_failing(false);
    harness
        .send(Command::new(Service::Audio, "refresh", ""))
        .await;
    let recovered = harness
        .wait_view(|view| {
            view.error.is_none()
                && view
                    .items
                    .get("sound")
                    .is_some_and(|items| items[0].text == "50")
        })
        .await;
    assert_eq!(sound_item(&recovered).text, "50");
    harness.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_errors_persist_until_a_successful_write() {
    let env = FakeEnv::new();
    env.set_failing_writes(true);
    let mut harness = Harness::start(env);
    harness
        .wait_view(|view| {
            view.items
                .get("sound")
                .is_some_and(|items| items[0].text == "50")
        })
        .await;

    harness
        .send(Command::new(Service::Audio, "set-volume", "sink").value(40))
        .await;
    let failed = harness
        .wait_view(|view| {
            view.error.is_some()
                && view
                    .items
                    .get("sound")
                    .is_some_and(|items| items[0].text == "50")
        })
        .await;
    let error = failed.error.clone().unwrap();
    assert!(
        error.contains("set-sink-volume"),
        "unexpected error: {error}"
    );
    assert_eq!(sound_item(&failed).text, "50");

    tokio::time::sleep(Duration::from_millis(150)).await;
    let still_failed = (**harness.updates_rx.borrow_and_update()).clone();
    assert!(still_failed.error.is_some());
    assert_eq!(sound_item(&still_failed).text, "50");

    harness.env.set_failing_writes(false);
    harness
        .send(Command::new(Service::Audio, "set-volume", "sink").value(40))
        .await;
    let recovered = harness
        .wait_view(|view| {
            view.error.is_none()
                && view
                    .items
                    .get("sound")
                    .is_some_and(|items| items[0].text == "40")
        })
        .await;
    assert_eq!(sound_item(&recovered).text, "40");
    assert_eq!(
        harness.env.state()["sinks"][0]["volume"]["front-left"]["value"],
        raw(40)
    );
    harness.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn middle_click_action_opens_sound_settings_script() {
    let env = FakeEnv::new();
    let marker = env.install_sound_settings_script();
    let mut harness = Harness::start(env);
    let view = harness
        .wait_view(|view| {
            view.items
                .get("sound")
                .is_some_and(|items| items[0].text == "50")
        })
        .await;
    let Action::Send(command) = sound_item(&view).middle.clone() else {
        panic!("expected middle click to send a command");
    };
    harness.send(command).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if std::fs::read_to_string(&marker)
            .map(|text| text.contains("opened"))
            .unwrap_or(false)
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "sound settings script was not launched"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    harness.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closed_command_channel_exits_promptly() {
    let harness = Harness::start(FakeEnv::new());
    tokio::time::sleep(Duration::from_millis(60)).await;
    harness.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn volume_is_flushed_before_route_changes_and_bound_to_device() {
    let mut harness = Harness::start(FakeEnv::new());
    let initial = harness
        .wait_view(|view| {
            view.items
                .get("sound")
                .is_some_and(|items| items[0].text == "50")
        })
        .await;
    let mut slider = audio_panel(&initial)
        .rows
        .iter()
        .find_map(|row| match row {
            Row::Slider { label, command, .. } if label == "Output volume" => Some(command.clone()),
            _ => None,
        })
        .expect("output slider");
    assert_eq!(slider.input, SINK_DEFAULT);
    slider.value = 33;
    harness.send(slider).await;
    harness
        .send(Command::new(Service::Audio, "set-default-sink", SINK_BT))
        .await;
    harness
        .wait_view(|view| {
            view.items
                .get("sound")
                .is_some_and(|items| items[0].text == "70")
                && view.error.is_none()
        })
        .await;
    let log = harness.env.log();
    let volume_index = log
        .lines()
        .position(|line| line == format!("set-sink-volume {SINK_DEFAULT} 33%"))
        .expect("bound volume write before route change");
    let route_index = log
        .lines()
        .position(|line| line == format!("set-default-sink {SINK_BT}"))
        .expect("route change write");
    assert!(volume_index < route_index);
    assert!(
        log.lines()
            .filter(|line| line.starts_with("set-sink-volume"))
            .all(|line| !line.contains("@DEFAULT"))
    );
    let state = harness.env.state();
    assert_eq!(state["default_sink"], SINK_BT);
    assert_eq!(sink_raw_volume(&state, SINK_DEFAULT), Some(raw(33)));
    assert_eq!(sink_raw_volume(&state, SINK_BT), Some(raw(70)));

    harness
        .send(Command::new(Service::Audio, "set-volume", "sink").value(44))
        .await;
    let mut profile = Command::new(Service::Audio, "set-profile", CARD_BT);
    profile.input = "headset-head-unit".to_owned();
    harness.send(profile).await;
    harness
        .wait_view(|view| {
            audio_panel(view)
                .rows
                .iter()
                .any(|row| matches!(row, Row::Text(text) if text.contains("Headset Head Unit")))
                && view.error.is_none()
        })
        .await;
    let log = harness.env.log();
    let volume_index = log
        .lines()
        .position(|line| line == format!("set-sink-volume {SINK_BT} 44%"))
        .expect("bound volume write before profile change");
    let profile_index = log
        .lines()
        .position(|line| line == format!("set-card-profile {CARD_BT} headset-head-unit"))
        .expect("profile write");
    assert!(volume_index < profile_index);
    assert_eq!(
        sink_raw_volume(&harness.env.state(), SINK_BT),
        Some(raw(44))
    );
    harness.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn external_default_change_during_debounce_keeps_queued_device() {
    let mut harness = Harness::start(FakeEnv::new());
    harness
        .wait_view(|view| {
            view.items
                .get("sound")
                .is_some_and(|items| items[0].text == "50")
        })
        .await;

    let initial = harness
        .wait_view(|view| {
            view.items
                .get("sound")
                .is_some_and(|items| items[0].text == "50")
        })
        .await;
    let mut slider = audio_panel(&initial)
        .rows
        .iter()
        .find_map(|row| match row {
            Row::Slider { label, command, .. } if label == "Output volume" => Some(command.clone()),
            _ => None,
        })
        .expect("output slider");
    assert_eq!(slider.input, SINK_DEFAULT);
    slider.value = 33;
    harness.send(slider).await;
    harness
        .wait_view(|view| {
            view.items
                .get("sound")
                .is_some_and(|items| items[0].text == "33")
        })
        .await;
    harness.wait_subscription_started().await;
    let mut state = harness.env.state();
    state["default_sink"] = json!(SINK_BT);
    harness.env.set_state(&state);
    harness.env.push_event("Event 'change' on server #0");

    harness
        .wait_view(|view| {
            view.items
                .get("sound")
                .is_some_and(|items| items[0].text == "70")
                && view.error.is_none()
        })
        .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while harness
        .env
        .first_log_line_containing(&format!("set-sink-volume {SINK_DEFAULT} 33%"))
        .is_none()
        || sink_raw_volume(&harness.env.state(), SINK_DEFAULT) != Some(raw(33))
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "bound volume write did not appear"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let log = harness.env.log();
    assert!(
        log.lines()
            .filter(|line| line.starts_with("set-sink-volume"))
            .all(|line| line.contains(SINK_DEFAULT))
    );
    assert!(
        !log.lines()
            .any(|line| line == format!("set-sink-volume {SINK_BT} 33%"))
    );
    let state = harness.env.state();
    assert_eq!(state["default_sink"], SINK_BT);
    assert_eq!(sink_raw_volume(&state, SINK_DEFAULT), Some(raw(33)));
    assert_eq!(sink_raw_volume(&state, SINK_BT), Some(raw(70)));
    harness.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relative_adjust_refreshes_before_deriving_level() {
    let mut harness = Harness::start(FakeEnv::new());
    let initial = harness
        .wait_view(|view| {
            view.items
                .get("sound")
                .is_some_and(|items| items[0].text == "50")
        })
        .await;
    let Action::Send(adjust) = sound_item(&initial).up.clone() else {
        panic!("expected scroll up action");
    };
    assert_eq!(adjust.input, SINK_DEFAULT);
    let mut state = harness.env.state();
    set_sink_volume_in_state(&mut state, SINK_DEFAULT, 20);
    harness.env.set_state(&state);

    harness.send(adjust).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while harness
        .env
        .first_log_line_containing(&format!("set-sink-volume {SINK_DEFAULT} 25%"))
        .is_none()
        || sink_raw_volume(&harness.env.state(), SINK_DEFAULT) != Some(raw(25))
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "relative adjustment did not refresh and derive from current level"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let view = harness
        .wait_view(|view| {
            view.items
                .get("sound")
                .is_some_and(|items| items[0].text == "25")
                && view.error.is_none()
        })
        .await;
    assert_eq!(sound_item(&view).text, "25");
    assert_eq!(
        sink_raw_volume(&harness.env.state(), SINK_DEFAULT),
        Some(raw(25))
    );
    assert!(harness.env.log_count("--format=json info") >= 2);
    harness.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_snapshot_invalidates_controls_and_retries_without_manual_refresh() {
    let mut harness = Harness::start(FakeEnv::new());
    harness
        .wait_view(|view| {
            view.items
                .get("sound")
                .is_some_and(|items| items[0].text == "50")
        })
        .await;

    harness.wait_subscription_started().await;
    harness.env.set_failing_reads(true);
    harness.env.push_event("Event 'change' on sink #1");
    let failed = harness
        .wait_view(|view| {
            view.error.is_some()
                && view
                    .items
                    .get("sound")
                    .is_some_and(|items| items[0].text == "\u{2014}")
        })
        .await;
    assert!(
        audio_panel(&failed)
            .rows
            .iter()
            .all(|row| !matches!(row, Row::Slider { .. }))
    );
    assert!(
        button_texts(audio_panel(&failed))
            .iter()
            .all(|text| !text.contains("Speakers"))
    );

    harness.env.set_failing_reads(false);
    let recovered = harness
        .wait_view(|view| {
            view.error.is_none()
                && view
                    .items
                    .get("sound")
                    .is_some_and(|items| items[0].text == "50")
                && slider_value(audio_panel(view), "Output volume") == Some(50)
        })
        .await;
    assert_eq!(sound_item(&recovered).text, "50");
    harness.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn immediate_subscribe_exit_does_not_retrigger_reads() {
    let env = FakeEnv::new();
    env.set_subscribe_exit_after(Some(0.0));
    let mut harness = Harness::start(env);
    harness
        .wait_view(|view| {
            view.items
                .get("sound")
                .is_some_and(|items| items[0].text == "50")
        })
        .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while harness.env.subscribe_starts() < 2 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "subscription did not retry"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        harness.env.log_count("--format=json info"),
        1,
        "immediate subscribe exits must not trigger snapshot reads"
    );
    harness.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn aborting_run_future_stops_backend_and_subscription() {
    let env = FakeEnv::new();
    env.set_hanging_reads(true);
    let mut harness = Harness::start(env);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let pid = loop {
        if let Some(pid) = harness.env.subscribe_pid() {
            break pid;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "subscription did not start"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    };
    assert!(process_running(pid));
    harness.abort_run().await;
    let deadline = tokio::time::Instant::now() + Duration::from_millis(900);
    while process_running(pid) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "subscription child survived dropping the run future"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    harness.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_mute_and_device_commands_do_not_retarget_after_replacement() {
    let mut harness = Harness::start(FakeEnv::new());
    harness
        .wait_view(|view| {
            view.items
                .get("sound")
                .is_some_and(|items| items[0].text == "50")
        })
        .await;
    harness.wait_subscription_started().await;

    let mut state = harness.env.state();
    state["sinks"] = json!([sink_json(SINK_BT, "Desk Headset", 70, false, true, true)]);
    state["default_sink"] = json!(SINK_BT);
    harness.env.set_state(&state);
    harness.env.push_event("Event 'change' on server #0");
    harness
        .wait_view(|view| {
            view.items
                .get("sound")
                .is_some_and(|items| items[0].text == "70")
                && view.error.is_none()
                && button_texts(audio_panel(view))
                    .iter()
                    .all(|text| !text.contains("Speakers"))
        })
        .await;

    let mut stale_mute = Command::new(Service::Audio, "mute", "sink");
    stale_mute.input = SINK_DEFAULT.to_owned();
    harness.send(stale_mute).await;
    harness
        .wait_view(|view| {
            view.error
                .as_deref()
                .is_some_and(|error| error.contains("no longer available"))
        })
        .await;
    assert_eq!(harness.env.log_count("set-sink-mute"), 0);
    assert_eq!(harness.env.state()["sinks"][0]["mute"], false);
    assert_eq!(harness.env.state()["default_sink"], SINK_BT);

    harness
        .send(Command::new(
            Service::Audio,
            "set-default-sink",
            SINK_DEFAULT,
        ))
        .await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(harness.env.log_count("set-default-sink"), 0);
    assert_eq!(harness.env.state()["default_sink"], SINK_BT);
    harness.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn named_mute_buttons_send_idempotent_intent_on_duplicate_clicks() {
    let mut harness = Harness::start(FakeEnv::new());
    let initial = harness
        .wait_view(|view| {
            view.items
                .get("sound")
                .is_some_and(|items| items[0].text == "50")
        })
        .await;
    let mute_input = find_button(audio_panel(&initial), "Mute input")
        .expect("mute input button")
        .left
        .clone();
    let Action::Send(mute_input) = mute_input else {
        panic!("expected set-mute action");
    };
    assert_eq!(mute_input.verb, "set-mute");
    assert_eq!(mute_input.value, 1);
    assert_eq!(mute_input.input, SOURCE_DEFAULT);

    harness.send(mute_input.clone()).await;
    harness.send(mute_input).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while harness.env.log_count("set-source-mute alsa_input.mic 1") < 2
        || harness.env.state()["sources"][0]["mute"] != true
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "duplicate mute clicks did not complete"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let view = harness
        .wait_view(|view| {
            view.error.is_none()
                && audio_panel(view).rows.iter().any(|row| {
                    matches!(row, Row::Buttons(items) if items.iter().any(|item| item.text == "Unmute input"))
                })
        })
        .await;
    assert_eq!(harness.env.log_count("set-source-mute alsa_input.mic 1"), 2);
    assert_eq!(
        harness
            .env
            .log_count("set-source-mute alsa_input.mic toggle"),
        0
    );
    assert_eq!(harness.env.state()["sources"][0]["mute"], true);
    let unmute_input = find_button(audio_panel(&view), "Unmute input").unwrap();
    match &unmute_input.left {
        Action::Send(command) => {
            assert_eq!(command.verb, "set-mute");
            assert_eq!(command.value, 0);
            assert_eq!(command.input, SOURCE_DEFAULT);
        }
        _ => panic!("unexpected unmute input action"),
    }
    harness.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_commands_flushes_pending_volume_before_releasing_backend() {
    let mut harness = Harness::start(FakeEnv::new());
    let initial = harness
        .wait_view(|view| {
            view.items
                .get("sound")
                .is_some_and(|items| items[0].text == "50")
        })
        .await;
    let mut output_slider = audio_panel(&initial)
        .rows
        .iter()
        .find_map(|row| match row {
            Row::Slider { label, command, .. } if label == "Output volume" => Some(command.clone()),
            _ => None,
        })
        .expect("output slider");
    assert_eq!(output_slider.input, SINK_DEFAULT);
    let mut input_slider = audio_panel(&initial)
        .rows
        .iter()
        .find_map(|row| match row {
            Row::Slider { label, command, .. } if label == "Input volume" => Some(command.clone()),
            _ => None,
        })
        .expect("input slider");
    assert_eq!(input_slider.input, SOURCE_DEFAULT);

    output_slider.value = 10;
    harness.send(output_slider.clone()).await;
    output_slider.value = 33;
    harness.send(output_slider).await;
    input_slider.value = 25;
    harness.send(input_slider).await;
    let env = harness.close().await;

    let log = env.log();
    assert!(
        log.lines()
            .any(|line| line == format!("set-sink-volume {SINK_DEFAULT} 33%"))
    );
    assert!(
        log.lines()
            .any(|line| line == format!("set-source-volume {SOURCE_DEFAULT} 25%"))
    );
    assert_eq!(env.log_count("set-sink-volume"), 1);
    assert_eq!(env.log_count("set-source-volume"), 1);
    let state = env.state();
    assert_eq!(sink_raw_volume(&state, SINK_DEFAULT), Some(raw(33)));
    assert_eq!(source_raw_volume(&state, SOURCE_DEFAULT), Some(raw(25)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn graceful_close_is_bounded_and_releases_subscription() {
    let env = FakeEnv::new();
    env.set_hanging_reads(true);
    let harness = Harness::start(env);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let pid = loop {
        if let Some(pid) = harness.env.subscribe_pid() {
            break pid;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "subscription did not start"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    };
    let started = tokio::time::Instant::now();
    harness.close().await;
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "graceful close must be bounded within the manager abort window"
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while process_running(pid) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "subscription child survived graceful close"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

fn snapshot_with_outputs(outputs: Value, default_name: Option<&str>) -> BackendSnapshot {
    let outputs = pactl::parse_devices_json(
        &outputs.to_string(),
        pactl::ChannelKind::Output,
        default_name,
    )
    .unwrap();
    let inputs = pactl::parse_devices_json("[]", pactl::ChannelKind::Input, None).unwrap();
    BackendSnapshot {
        state: Some(AudioState {
            outputs,
            inputs,
            cards: Vec::new(),
        }),
        error: None,
    }
}

#[test]
fn bar_icons_and_details_cover_volume_bluetooth_mute_and_overrides() {
    let cases = [
        (
            25,
            false,
            false,
            "audio-volume-low-symbolic",
            "25% \u{b7} Speakers",
        ),
        (
            50,
            false,
            false,
            "audio-volume-medium-symbolic",
            "50% \u{b7} Speakers",
        ),
        (
            80,
            false,
            false,
            "audio-volume-high-symbolic",
            "80% \u{b7} Speakers",
        ),
        (
            50,
            true,
            false,
            "audio-volume-muted-symbolic",
            "Muted \u{b7} Speakers",
        ),
        (
            0,
            false,
            false,
            "audio-volume-muted-symbolic",
            "0% \u{b7} Speakers",
        ),
    ];
    for (pct, muted, bluetooth, icon, detail) in cases {
        let snapshot = snapshot_with_outputs(
            json!([sink_json(
                SINK_DEFAULT,
                "Speakers",
                pct,
                muted,
                true,
                bluetooth
            )]),
            Some(SINK_DEFAULT),
        );
        let view = build_view(&snapshot, &Settings::default());
        let item = sound_item(&view);
        assert!(item.icon == Some(Icon::Name(icon.to_owned())));
        assert_eq!(item.detail, detail);
    }

    let bluetooth = snapshot_with_outputs(
        json!([sink_json(SINK_BT, "Desk Headset", 70, false, true, true)]),
        Some(SINK_BT),
    );
    let view = build_view(&bluetooth, &Settings::default());
    let item = sound_item(&view);
    assert!(item.icon == Some(Icon::Name("audio-headphones-symbolic".to_owned())));
    assert_eq!(item.detail, "70% \u{b7} Desk Headset");

    let bluetooth_muted = snapshot_with_outputs(
        json!([sink_json(SINK_BT, "Desk Headset", 70, true, true, true)]),
        Some(SINK_BT),
    );
    let view = build_view(&bluetooth_muted, &Settings::default());
    let item = sound_item(&view);
    assert!(item.icon == Some(Icon::Name("audio-volume-muted-symbolic".to_owned())));
    assert_eq!(item.detail, "Muted \u{b7} Desk Headset");

    let long_name = snapshot_with_outputs(
        json!([sink_json(
            SINK_BT,
            "Very Long Bluetooth Headphones Name",
            70,
            false,
            true,
            true
        )]),
        Some(SINK_BT),
    );
    let long_view = build_view(&long_name, &Settings::default());
    let long_item = sound_item(&long_view);
    let detail = long_item.detail.clone();
    assert!(detail.starts_with("70% \u{b7} "));
    assert!(detail.ends_with('\u{2026}'));
    assert!(detail.chars().count() <= "70% \u{b7} ".chars().count() + 18 + 1);

    let no_output = BackendSnapshot {
        state: Some(AudioState::default()),
        error: None,
    };
    let view = build_view(&no_output, &Settings::default());
    let item = sound_item(&view);
    assert!(item.icon == Some(Icon::Name("audio-volume-muted-symbolic".to_owned())));
    assert_eq!(item.detail, "No output");
    let panel = audio_panel(&view);
    let empty_output = find_button(panel, "No output device").unwrap();
    assert!(empty_output.left == Action::None);
    assert!(empty_output.icon == Some(Icon::Name("audio-speakers-symbolic".to_owned())));

    let mut config = Config::default();
    config
        .icons
        .insert("sound".to_owned(), "user-override-icon".to_owned());
    let settings = Settings {
        panel_epoch: 0,
        config: Arc::new(config),
        panel: None,
    };
    let overridden = build_view(&bluetooth_muted, &settings);
    assert!(sound_item(&overridden).icon == Some(Icon::Name("user-override-icon".to_owned())));
}
