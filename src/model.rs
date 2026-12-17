use serde::Deserialize;
use std::{collections::BTreeMap, sync::Arc};
use tokio::sync::{mpsc, watch};

#[derive(Clone, Debug, PartialEq, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub bar: BarConfig,
    pub speed: SpeedConfig,
    pub icons: BTreeMap<String, String>,
    pub colors: BTreeMap<String, u32>,
    pub hidden_apps: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BarConfig {
    pub height: u32,
    pub button_min_width: u32,
    pub right: Vec<String>,
}
/// Order is the default presentation order. A module without a service is
/// owned by the bar surface itself.
pub const MODULES: &[(&str, Option<Service>)] = &[
    ("idle", None),
    ("sound", Some(Service::Audio)),
    ("network", Some(Service::Network)),
    ("bluetooth", Some(Service::Network)),
    ("brightness", Some(Service::System)),
    ("tray", Some(Service::Tray)),
    ("power", Some(Service::System)),
    ("clock", Some(Service::System)),
    ("speed", Some(Service::Network)),
];

impl Default for BarConfig {
    fn default() -> Self {
        Self {
            height: 30,
            button_min_width: 80,
            right: MODULES.iter().map(|(key, _)| key.to_string()).collect(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SpeedConfig {
    pub interval_seconds: u64,
    pub interfaces: Vec<String>,
}
impl Default for SpeedConfig {
    fn default() -> Self {
        Self {
            interval_seconds: 5,
            interfaces: "wlp0s20f3 ppp0 wwp0s20f0u5u3i1 enp0s20f0u1 enp0s20f0u1u4 enp0s20f0u1u3u2"
                .split_whitespace()
                .map(String::from)
                .collect(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Service {
    Desktop,
    System,
    Network,
    Tray,
    Audio,
}

/// No Debug or serialization for commands carrying input.
#[derive(Clone, PartialEq, Eq)]
pub struct Command {
    /// The compositor connection that supplied an interactive target. Zero for
    /// commands without a presentation snapshot, including the CLI.
    pub epoch: u64,
    pub service: Service,
    pub verb: String,
    pub target: String,
    pub value: i32,
    pub input: String,
}
impl Command {
    pub fn new(service: Service, verb: &str, target: impl Into<String>) -> Self {
        Self {
            epoch: 0,
            service,
            verb: verb.into(),
            target: target.into(),
            value: 0,
            input: String::new(),
        }
    }
    pub fn value(mut self, v: i32) -> Self {
        self.value = v;
        self
    }
}

#[derive(Clone, PartialEq, Eq, Default)]
pub enum Action {
    #[default]
    None,
    Send(Command),
    Panel(String),
    Open(String, Command),
    Close,
    Inhibit,
}
#[derive(Clone, PartialEq, Eq)]
pub enum Icon {
    Name(String),
    Rgba {
        width: u32,
        height: u32,
        pixels: Arc<[u8]>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Indicator {
    On,
    Off,
    Unknown,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct Item {
    pub id: String,
    pub text: String,
    pub detail: String,
    pub indicator: Option<Indicator>,
    pub tooltip: String,
    pub icon: Option<Icon>,
    pub background: Option<u32>,
    pub foreground: Option<u32>,
    pub left: Action,
    pub right: Action,
    pub middle: Action,
    pub up: Action,
    pub down: Action,
}
#[derive(Clone, PartialEq, Eq)]
pub enum Row {
    Text(String),
    Heading(String),
    Buttons(Vec<Item>),
    /// Logical CPU index and measured utilization (0–100 percent).
    CpuGrid(Vec<(usize, u32)>),
    Slider {
        label: String,
        value: i32,
        min: i32,
        max: i32,
        command: Command,
    },
    Password {
        label: String,
        submit: Command,
    },
    Separator,
    Calendar,
}
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Panel {
    pub title: String,
    pub radio: Option<bool>,
    pub rows: Vec<Row>,
}
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Task {
    pub id: u64,
    pub title: String,
    pub app_id: String,
    pub workspace: u64,
    pub column: Option<usize>,
    pub tile: usize,
    /// True even if all the other members of this column are hidden.
    pub stacked: bool,
    pub focused: bool,
    pub urgent: bool,
    pub casting: bool,
    pub floating: bool,
}
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Screen {
    pub focused: bool,
    /// Focus across outputs, falling back to the focused workspace's active
    /// window while a layer surface has keyboard focus. For presentation only.
    pub global_focus: Option<u64>,
    /// Advances when focus moves, even if a batch ends on the original window.
    pub focus_revision: u64,
    pub epoch: u64,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub tasks: Vec<Task>,
    pub workspace: Option<Item>,
    /// Exact, resolution-compatible display modes for the Power popup.
    pub rates: Vec<Item>,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct View {
    /// Non-tray modules have a single item per module. Tray may have many.
    pub items: BTreeMap<String, Vec<Item>>,
    pub panels: BTreeMap<String, Panel>,
    pub screens: Vec<Screen>,
    pub error: Option<String>,
}
impl View {
    pub fn item(&mut self, item: Item) {
        self.items.insert(item.id.clone(), vec![item]);
    }
}

#[derive(Clone, Default, PartialEq)]
pub struct Settings {
    /// Changes even if a rapid close and reopen coalesce to the same page.
    pub panel_epoch: u64,
    pub config: Arc<Config>,
    pub panel: Option<String>,
}
pub struct Context {
    pub settings: watch::Receiver<Settings>,
    pub updates: watch::Sender<Arc<View>>,
    pub commands: mpsc::Receiver<Command>,
}
impl Context {
    pub fn publish(&self, view: View) {
        self.updates.send_if_modified(move |old| {
            if **old == view {
                return false;
            }
            *old = Arc::new(view);
            true
        });
    }
}
#[derive(Clone, Default)]
pub struct Snapshot {
    pub config: Arc<Config>,
    pub views: BTreeMap<Service, Arc<View>>,
    pub errors: Vec<String>,
}
impl Snapshot {
    pub fn screens(&self) -> &[Screen] {
        self.views
            .get(&Service::Desktop)
            .map_or(&[], |v| &v.screens)
    }
    pub fn items(&self, name: &str) -> &[Item] {
        self.views
            .values()
            .find_map(|v| v.items.get(name))
            .map_or(&[], Vec::as_slice)
    }
    pub fn panel(&self, name: &str) -> Option<&Panel> {
        self.views.values().find_map(|v| v.panels.get(name))
    }
}

/// Foreground handle. The owner connects its channels to a Tokio runtime.
/// The UI listens on 'events' once for all surfaces.
#[derive(Clone)]
pub struct Frontend {
    pub state: watch::Receiver<Arc<Snapshot>>,
    pub events: async_channel::Receiver<UiEvent>,
    pub commands: watch::Receiver<BTreeMap<Service, mpsc::Sender<Command>>>,
    pub visible: watch::Sender<Option<String>>,
}
#[derive(Clone, Debug)]
pub enum UiEvent {
    Changed,
    Panel(String),
    Quit,
}
impl Frontend {
    pub fn send(&self, cmd: Command) -> bool {
        self.commands
            .borrow()
            .get(&cmd.service)
            .is_some_and(|queue| queue.try_send(cmd).is_ok())
    }
}

/// Events from a child control, anchored to the bar-local logical x coordinate.
pub type Dispatch = std::rc::Rc<dyn Fn(Action, f32, &mut gpui::Window, &mut gpui::App)>;
pub type IconView = std::rc::Rc<dyn Fn(&Icon, f32, &mut gpui::App) -> gpui::AnyElement>;
