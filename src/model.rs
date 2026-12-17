use serde::Deserialize;
use std::{collections::BTreeMap, sync::Arc};
use tokio::sync::{mpsc, watch};

#[derive(Clone, Debug, PartialEq, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub bar: BarConfig,
    pub sway: SwayConfig,
    pub speed: SpeedConfig,
    pub icons: BTreeMap<String, String>,
    pub colors: BTreeMap<String, u32>,
    pub hidden_apps: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SwayConfig {
    pub layout_mode: LayoutMode,
    /// Workspace numbers reserved for named layouts or output assignments.
    pub reserved_workspaces: Vec<u32>,
    pub native_apps: Vec<String>,
    /// Named argument vectors, executed directly without a shell.
    pub launchers: BTreeMap<String, Vec<String>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LayoutMode {
    #[default]
    Native,
    Manual,
    Solo,
}
impl SwayConfig {
    pub fn workspace_layouts(&self) -> bool {
        self.layout_mode != LayoutMode::Native
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BarConfig {
    pub height: u32,
    pub button_min_width: u32,
    pub right: Vec<String>,
}
/// Service ownership in default presentation order.
pub const MODULES: &[(&str, Service)] = &[
    ("tray", Service::Tray),
    ("sound", Service::Audio),
    ("bluetooth", Service::Network),
    ("network", Service::Network),
    ("brightness", Service::System),
    ("power", Service::System),
    ("clock", Service::System),
    ("speed", Service::Network),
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
    /// One dashboard action, independent status for each radio.
    NetworkLink {
        button: Box<Item>,
        wifi: Indicator,
        mobile: Indicator,
    },
    /// Logical CPU index and measured percentage. None until two samples exist.
    CpuGrid(Vec<(usize, Option<u32>)>),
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
/// The backend decides which layout operations this task can participate in.
/// A focus-only backend can leave these at their defaults.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct TaskActions {
    pub cycle: bool,
    pub maximize: bool,
    pub reorder: bool,
    pub stack: bool,
    pub split: SplitSupport,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum SplitSupport {
    /// Don't offer a split control.
    #[default]
    Unsupported,
    Available,
    AcrossWorkspaces,
    /// The user can get an explanation even if siblings are hidden.
    Stacked,
    Unknown,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct Task {
    pub id: u64,
    pub title: String,
    pub app_id: String,
    pub workspace: u64,
    /// A backend listing multiple layouts can distinguish exposed windows.
    pub in_view: Option<bool>,
    /// Opaque group identity within this screen. The strip assigns numbers.
    pub group: Option<u64>,
    pub actions: TaskActions,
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

/// A read-only switcher presentation. The backend owns the actual targets.
#[derive(Clone, PartialEq, Eq)]
pub struct SwitchPreview {
    pub epoch: u64,
    pub serial: u64,
    pub labels: Vec<SwitchEntry>,
    pub selected: usize,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct SwitchEntry {
    pub app_id: String,
    /// Opaque Wayland handle for this exact surface, never a focus target.
    pub toplevel: Option<String>,
    pub title: String,
    pub location: String,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct View {
    pub switcher: Option<SwitchPreview>,
    /// Non-tray modules have a single item per module. Tray may have many.
    pub items: BTreeMap<String, Vec<Item>>,
    /// Tray slot whose right-click action opens NetworkManager's applet menu.
    pub network_applet_id: Option<String>,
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

    /// Use the applet's own live menu, including its path/generation stamp.
    /// Keep its icon if there is no signal button to take over the menu.
    fn network_applet(&self) -> Option<&Item> {
        let tray = self.views.get(&Service::Tray)?;
        let id = tray.network_applet_id.as_deref()?;
        if !self.config.bar.right.iter().any(|m| m == "network")
            || !self.config.bar.right.iter().any(|m| m == "tray")
        {
            return None;
        }
        let signal = self.items("network").first()?;
        if signal.icon.is_none() && signal.text.is_empty() {
            return None;
        }
        let applet = tray.items.get("tray")?.iter().find(|item| item.id == id)?;
        let Action::Open(panel, _) = &applet.right else {
            return None;
        };
        tray.panels.contains_key(panel).then_some(applet)
    }

    /// Use the same filtered list for layout, painting and overflow.
    pub fn visible_items(&self, name: &str) -> impl Iterator<Item = &Item> {
        let hidden = if name == "tray" {
            self.network_applet()
        } else {
            None
        };
        self.items(name)
            .iter()
            .filter(move |item| hidden.is_none_or(|applet| item.id != applet.id))
    }

    pub fn bar_items(&self, name: &str) -> Vec<Item> {
        let mut items: Vec<_> = self.visible_items(name).cloned().collect();
        if name == "network"
            && let Some(signal) = items.first_mut()
        {
            signal.middle = Action::None;
            if let Some(applet) = self.network_applet() {
                signal.right = applet.right.clone();
                signal.tooltip.push_str("\nRight-click for NetworkManager");
            }
        }
        items
    }
    pub fn panel(&self, name: &str) -> Option<&Panel> {
        self.views.values().find_map(|v| v.panels.get(name))
    }
}

/// Foreground handle. The owner connects its channels to a Tokio runtime.
/// The UI listens on 'events' once for all surfaces.
#[derive(Clone)]
pub struct Frontend {
    pub fixed_popup_layer: bool,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn example() -> Snapshot {
        let mut network = View::default();
        network.item(Item {
            id: "network".into(),
            icon: Some(Icon::Name("network-wireless-symbolic".into())),
            left: Action::Panel("network".into()),
            right: Action::Panel("network".into()),
            ..Item::default()
        });
        let mut tray = View {
            network_applet_id: Some("tray-1".into()),
            ..View::default()
        };
        let mut command = Command::new(Service::Tray, "menu-open", "tray-1");
        command.input = "7:/Menu".into();
        tray.panels.insert("tray-menu-1".into(), Panel::default());
        tray.items.insert(
            "tray".into(),
            vec![
                Item {
                    id: "tray-1".into(),
                    right: Action::Open("tray-menu-1".into(), command),
                    ..Item::default()
                },
                Item {
                    id: "tray-2".into(),
                    text: "Other".into(),
                    ..Item::default()
                },
            ],
        );
        Snapshot {
            views: BTreeMap::from([
                (Service::Network, Arc::new(network)),
                (Service::Tray, Arc::new(tray)),
            ]),
            ..Snapshot::default()
        }
    }

    #[test]
    fn signal_reuses_stamped_applet_action_without_hiding_the_menu_or_other_icons() {
        let mut snapshot = example();
        let bar = snapshot.bar_items("network");
        assert!(bar[0].left == Action::Panel("network".into()));
        assert!(bar[0].right == snapshot.items("tray")[0].right);
        assert!(bar[0].middle == Action::None);
        assert!(snapshot.panel("tray-menu-1").is_some());
        assert_eq!(snapshot.visible_items("tray").count(), 1);
        assert_eq!(snapshot.bar_items("tray")[0].id, "tray-2");
        assert_eq!(snapshot.items("tray").len(), 2);
        snapshot.views.remove(&Service::Tray);
        let fallback = snapshot.bar_items("network");
        assert!(fallback[0].right == Action::Panel("network".into()));
        assert!(fallback[0].middle == Action::None);
    }

    #[test]
    fn only_hide_applet_if_both_controls_and_the_menu_are_available() {
        let mut snapshot = example();
        Arc::make_mut(&mut snapshot.config).bar.right = vec!["tray".into()];
        assert_eq!(snapshot.bar_items("tray").len(), 2);
        let mut snapshot = example();
        snapshot.views.remove(&Service::Network);
        assert_eq!(snapshot.bar_items("tray").len(), 2);
        let mut snapshot = example();
        Arc::make_mut(snapshot.views.get_mut(&Service::Tray).unwrap())
            .panels
            .clear();
        assert_eq!(snapshot.bar_items("tray").len(), 2);
        assert!(snapshot.bar_items("network")[0].right == Action::Panel("network".into()));
    }
}
