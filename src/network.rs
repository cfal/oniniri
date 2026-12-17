//! Network, mobile broadband, Bluetooth and throughput service.
//!
//! Signals from NetworkManager, ModemManager and BlueZ on the system bus update
//! one immutable [`View`] per change. Explicit commands are queued and executed
//! one at a time off the async event loop; credential input is passed straight
//! to NetworkManager and never logged or stored.

mod dbus;
mod model;
mod speed;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::process::Stdio;
use std::time::{Duration, Instant};

use futures::StreamExt;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use zbus::Connection;

use crate::model::{Command, Context, Service, Settings};
use model::{ApIdentity, BtState, MmState, NmState, PendingWifi, RenderInput, Scope, render_view};
use speed::{CounterSample, SpeedSettings, SpeedTracker};

const QUIT_TIMEOUT: Duration = Duration::from_secs(8);
const SPEED_READ_TIMEOUT: Duration = Duration::from_secs(2);
const ACTION_CHANNEL: usize = 32;
const EVENT_CHANNEL: usize = 64;
const SIGNAL_QUEUE: usize = 64;
const MAX_SETTINGS_LAUNCHES: usize = 4;
const DIRTY_QUIET: Duration = Duration::from_millis(200);
const DIRTY_MAX_BATCH: Duration = Duration::from_millis(1000);
const SAFETY_REFRESH: Duration = Duration::from_secs(60);
const PROFILE_RETRY_START: Duration = Duration::from_millis(500);
const PROFILE_RETRY_MAX: Duration = Duration::from_secs(30);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum PanelScope {
    Wifi,
    Mobile,
    Bluetooth,
    None,
}

impl PanelScope {
    fn key(self) -> Option<&'static str> {
        match self {
            Self::Wifi => Some("wifi"),
            Self::Mobile => Some("mobile"),
            Self::Bluetooth => Some("bluetooth"),
            Self::None => None,
        }
    }
}

fn is_network_panel_name(name: &str) -> bool {
    matches!(name, "network" | "wifi" | "mobile")
}

#[derive(Clone, Copy)]
enum RadioTarget {
    Wifi,
    Wwan,
    Bluetooth,
}

impl RadioTarget {
    fn as_str(self) -> &'static str {
        match self {
            Self::Wifi => "wifi",
            Self::Wwan => "wwan",
            Self::Bluetooth => "bluetooth",
        }
    }

    fn panel(self) -> PanelScope {
        match self {
            Self::Wifi => PanelScope::Wifi,
            Self::Wwan => PanelScope::Mobile,
            Self::Bluetooth => PanelScope::Bluetooth,
        }
    }
}

#[derive(Clone, Copy)]
enum SettingsTarget {
    Wifi,
    Mobile,
    Pair,
}

impl SettingsTarget {
    fn panel(self) -> PanelScope {
        match self {
            Self::Wifi => PanelScope::Wifi,
            Self::Mobile => PanelScope::Mobile,
            Self::Pair => PanelScope::Bluetooth,
        }
    }
}

/// Which scopes and panel features the current settings actually display.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Demand {
    network_module: bool,
    network_panel: bool,
    bluetooth_panel: bool,
    main_panel: bool,
    nm: bool,
    mm: bool,
    bt: bool,
    speed: bool,
}

impl Demand {
    fn from_settings(settings: &Settings) -> Self {
        let right = &settings.config.bar.right;
        let has = |name: &str| right.iter().any(|module| module == name);
        let network_module = has("network");
        let bluetooth_module = has("bluetooth");
        let speed_module = has("speed");
        let panel = settings.panel.as_deref();
        let network_panel = panel.is_some_and(is_network_panel_name);
        let bluetooth_panel = panel == Some("bluetooth");
        let main_panel = panel == Some(model::QUICK_SETTINGS_PANEL);
        Self {
            network_module,
            network_panel,
            bluetooth_panel,
            main_panel,
            nm: network_module || network_panel || main_panel,
            mm: network_module || network_panel || main_panel,
            bt: bluetooth_module || bluetooth_panel || main_panel,
            speed: speed_module,
        }
    }

    fn wants(self, scope: Scope) -> bool {
        match scope {
            Scope::NetworkManager => self.nm,
            Scope::ModemManager => self.mm,
            Scope::Bluetooth => self.bt,
        }
    }

    fn needs_profiles(self) -> bool {
        self.network_panel || self.main_panel
    }

    fn nm_options(self, fetch_profiles: bool) -> dbus::NmFetchOptions {
        let full = self.main_panel;
        dbus::NmFetchOptions {
            devices: self.network_module || self.network_panel || full,
            active_wifi: self.network_module || self.network_panel || full,
            wifi_list: self.network_panel || full,
            profiles: fetch_profiles,
            active_connections: self.network_module || self.network_panel || full,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct ProfileCache {
    valid: bool,
    epoch: u64,
}

impl ProfileCache {
    fn invalidate(&mut self) {
        self.valid = false;
        self.epoch = self.epoch.wrapping_add(1);
    }

    fn should_fetch(&self, needed: bool) -> bool {
        needed && !self.valid
    }

    fn mark_loaded(&mut self, epoch: u64) {
        if epoch == self.epoch {
            self.valid = true;
        }
    }

    fn epoch(&self) -> u64 {
        self.epoch
    }
}

#[derive(Clone, Debug)]
struct ProfileRetryGate {
    retry_at: Option<Instant>,
    delay: Duration,
}

impl ProfileRetryGate {
    fn new() -> Self {
        Self {
            retry_at: None,
            delay: PROFILE_RETRY_START,
        }
    }

    fn blocked(&self, now: Instant) -> bool {
        self.retry_at.is_some_and(|at| now < at)
    }

    fn deadline(&self) -> Option<Instant> {
        self.retry_at
    }

    fn on_failed(&mut self, now: Instant) {
        self.retry_at = Some(now + self.delay);
        self.delay = (self.delay * 2).min(PROFILE_RETRY_MAX);
    }

    fn on_loaded(&mut self) {
        self.retry_at = None;
        self.delay = PROFILE_RETRY_START;
    }

    fn reset(&mut self) {
        self.on_loaded();
    }

    fn take_due(&mut self, now: Instant) -> bool {
        match self.retry_at {
            Some(at) if now >= at => {
                self.retry_at = None;
                true
            }
            _ => false,
        }
    }
}

fn profiles_due(engine: &Engine, demand: Demand, gate: &ProfileRetryGate, now: Instant) -> bool {
    engine.should_fetch_profiles(demand) && !gate.blocked(now)
}

#[derive(Clone, PartialEq, Eq)]
struct ServiceBinding {
    scope: Scope,
    owner: String,
}

/// No Debug or serialization: `WifiPassword` carries credential input.
enum ActionKind {
    SetRadio {
        target: RadioTarget,
        enabled: bool,
    },
    WifiJoin {
        ap_path: String,
        identity: ApIdentity,
    },
    WifiPassword {
        pending: PendingWifi,
        secret: String,
    },
    WifiDisconnect {
        device_path: String,
        interface: Option<String>,
    },
    ProfileActivate {
        profile_path: String,
        uuid: String,
    },
    ProfileDeactivate {
        active_path: String,
        uuid: String,
        connection: String,
    },
    BtConnect {
        mac: String,
    },
    BtDisconnect {
        mac: String,
    },
    OpenSettings {
        target: SettingsTarget,
    },
}

impl ActionKind {
    fn scope(&self) -> Option<Scope> {
        match self {
            Self::SetRadio { target, .. } => Some(match target {
                RadioTarget::Wifi | RadioTarget::Wwan => Scope::NetworkManager,
                RadioTarget::Bluetooth => Scope::Bluetooth,
            }),
            Self::WifiJoin { .. }
            | Self::WifiPassword { .. }
            | Self::WifiDisconnect { .. }
            | Self::ProfileActivate { .. }
            | Self::ProfileDeactivate { .. } => Some(Scope::NetworkManager),
            Self::BtConnect { .. } | Self::BtDisconnect { .. } => Some(Scope::Bluetooth),
            Self::OpenSettings { .. } => None,
        }
    }
}

struct Action {
    panel: PanelScope,
    panel_epoch: u64,
    request_id: u64,
    binding: Option<ServiceBinding>,
    kind: ActionKind,
}

impl Action {
    fn panel(&self) -> PanelScope {
        self.panel
    }
}

enum Outcome {
    Ok {
        refresh: Vec<Scope>,
        clear_pending: bool,
    },
    NeedsPassword {
        pending: PendingWifi,
    },
    Err {
        message: String,
        restore_pending: Option<PendingWifi>,
        refresh: Vec<Scope>,
    },
}

struct ActionDone {
    panel: PanelScope,
    panel_epoch: u64,
    request_id: u64,
    binding: Option<ServiceBinding>,
    outcome: Outcome,
}

enum ScopeSnapshot {
    Nm {
        fetch: dbus::NmFetchResult,
        profiles_epoch: u64,
    },
    Mm(MmState),
    Bt(BtState),
}

enum Event {
    Connected,
    Disconnected,
    Dirty {
        scope: Scope,
        settings_changed: bool,
    },
    Owner {
        scope: Scope,
        owner: Option<String>,
    },
    Snapshot {
        generation: u64,
        owner: Option<String>,
        scope: Scope,
        result: Result<ScopeSnapshot, ()>,
    },
    ActionDone(ActionDone),
    SpeedSample {
        generation: u64,
        counters: HashMap<String, CounterSample>,
    },
}

struct Engine {
    nm: NmState,
    mm: MmState,
    bt: BtState,
    speed: SpeedTracker,
    nm_owner: Option<String>,
    mm_owner: Option<String>,
    bt_owner: Option<String>,
    pending_wifi: Option<PendingWifi>,
    notices: BTreeMap<&'static str, String>,
    panel: Option<String>,
    panel_epoch: u64,
    next_request_id: u64,
    active_requests: BTreeMap<PanelScope, u64>,
    profiles: ProfileCache,
}

impl Engine {
    fn new(settings: Settings) -> Self {
        Self {
            nm: NmState::default(),
            mm: MmState::default(),
            bt: BtState::default(),
            speed: SpeedTracker::new(SpeedSettings::from_config(&settings.config.speed)),
            nm_owner: None,
            mm_owner: None,
            bt_owner: None,
            pending_wifi: None,
            notices: BTreeMap::new(),
            panel: settings.panel,
            panel_epoch: settings.panel_epoch,
            next_request_id: 0,
            active_requests: BTreeMap::new(),
            profiles: ProfileCache::default(),
        }
    }

    fn render(&self) -> crate::model::View {
        let input = RenderInput {
            nm: &self.nm,
            mm: &self.mm,
            bt: &self.bt,
            speed: self.speed.rates(),
            pending_wifi: self.pending_wifi.as_ref(),
            notices: &self.notices,
            nm_owner: self.nm_owner.as_deref(),
            bt_owner: self.bt_owner.as_deref(),
        };
        render_view(&input)
    }

    fn panel_open(&self, panel: PanelScope) -> bool {
        match panel {
            PanelScope::Wifi | PanelScope::Mobile => {
                self.panel.as_deref().is_some_and(is_network_panel_name)
            }
            PanelScope::Bluetooth => self.panel.as_deref() == Some("bluetooth"),
            PanelScope::None => false,
        }
    }

    fn set_active_request(&mut self, panel: PanelScope, request_id: u64) {
        self.active_requests.insert(panel, request_id);
    }

    fn request_is_current(&self, panel: PanelScope, request_id: u64) -> bool {
        self.active_requests.get(&panel).copied() == Some(request_id)
    }

    fn clear_active_request(&mut self, panel: PanelScope) {
        self.active_requests.remove(&panel);
    }

    fn clear_network_requests(&mut self) {
        self.active_requests.remove(&PanelScope::Wifi);
        self.active_requests.remove(&PanelScope::Mobile);
    }

    fn owner(&self, scope: Scope) -> Option<&str> {
        match scope {
            Scope::NetworkManager => self.nm_owner.as_deref(),
            Scope::ModemManager => self.mm_owner.as_deref(),
            Scope::Bluetooth => self.bt_owner.as_deref(),
        }
    }

    fn binding(&self, scope: Scope) -> Option<ServiceBinding> {
        Some(ServiceBinding {
            scope,
            owner: self.owner(scope)?.to_string(),
        })
    }

    /// Replace a service owner. Any change invalidates snapshots, profiles and
    /// pending UI state tied to the old service incarnation.
    fn set_owner(&mut self, scope: Scope, owner: Option<String>) -> bool {
        if self.owner(scope) == owner.as_deref() {
            return false;
        }
        match scope {
            Scope::NetworkManager => {
                self.nm_owner = owner;
                self.nm = NmState::default();
                self.pending_wifi = None;
                self.notices.remove("wifi");
                self.notices.remove("mobile");
                self.clear_network_requests();
                self.invalidate_profiles();
            }
            Scope::ModemManager => {
                self.mm_owner = owner;
                self.mm = MmState::default();
                self.notices.remove("mobile");
                self.clear_active_request(PanelScope::Mobile);
            }
            Scope::Bluetooth => {
                self.bt_owner = owner;
                self.bt = BtState::default();
                self.notices.remove("bluetooth");
                self.clear_active_request(PanelScope::Bluetooth);
            }
        }
        true
    }

    fn invalidate_profiles(&mut self) {
        self.profiles.invalidate();
        self.nm.saved_profiles.clear();
    }

    fn profiles_epoch(&self) -> u64 {
        self.profiles.epoch()
    }

    fn should_fetch_profiles(&self, demand: Demand) -> bool {
        self.profiles.should_fetch(demand.needs_profiles())
    }

    fn apply_nm_fetch(&mut self, fetch: dbus::NmFetchResult, profiles_epoch: u64) -> bool {
        let mut state = fetch.state;
        let mut retry_profiles = false;
        if profiles_epoch == self.profiles.epoch() {
            match fetch.profiles {
                dbus::ProfileFetch::Loaded(catalog) => {
                    self.profiles.mark_loaded(profiles_epoch);
                    state.saved_profiles = catalog.profiles;
                }
                dbus::ProfileFetch::NotRequested => {
                    state.saved_profiles = self.nm.saved_profiles.clone();
                }
                dbus::ProfileFetch::Failed => {
                    // Never cache a failed ListConnections or partial GetSettings
                    // result as complete; keep the catalog invalid and retry.
                    self.profiles.valid = false;
                    state.saved_profiles = self.nm.saved_profiles.clone();
                    retry_profiles = true;
                }
            }
        } else {
            state.saved_profiles = self.nm.saved_profiles.clone();
        }
        self.set_nm(state);
        retry_profiles
    }

    fn update_settings(&mut self, settings: Settings) -> bool {
        let old_panel = self.panel.clone();
        let old_epoch = self.panel_epoch;
        let speed_changed = self
            .speed
            .set_settings(SpeedSettings::from_config(&settings.config.speed));
        self.panel = settings.panel.clone();
        self.panel_epoch = settings.panel_epoch;
        if old_panel != self.panel || old_epoch != self.panel_epoch {
            // Closing, reopening or switching a panel discards stale prompts
            // and errors, including results still in flight.
            self.notices.clear();
            self.pending_wifi = None;
            self.active_requests.clear();
        }
        if !self.panel.as_deref().is_some_and(is_network_panel_name) {
            self.pending_wifi = None;
        }
        speed_changed
    }

    fn set_nm(&mut self, nm: NmState) {
        if let Some(pending) = &self.pending_wifi {
            let still_available = nm.available
                && nm.wireless_enabled == Some(true)
                && nm
                    .wifi_networks
                    .iter()
                    .any(|network| network.path == pending.ap_path);
            if !still_available {
                self.pending_wifi = None;
            }
        }
        self.nm = nm;
    }

    fn mark_unavailable(&mut self, scope: Scope) {
        match scope {
            Scope::NetworkManager => {
                self.nm = NmState::default();
                self.pending_wifi = None;
                self.clear_network_requests();
                self.invalidate_profiles();
            }
            Scope::ModemManager => self.mm = MmState::default(),
            Scope::Bluetooth => self.bt = BtState::default(),
        }
    }

    fn mark_disconnected(&mut self) {
        self.nm = NmState::default();
        self.mm = MmState::default();
        self.bt = BtState::default();
        self.nm_owner = None;
        self.mm_owner = None;
        self.bt_owner = None;
        self.pending_wifi = None;
        self.notices.clear();
        self.active_requests.clear();
        self.invalidate_profiles();
    }

    fn resume(&mut self) {
        self.speed.reset();
        self.pending_wifi = None;
        self.notices.clear();
        self.active_requests.clear();
    }

    fn panel_for_active(&self, path: &str) -> PanelScope {
        let Some(active) = self.nm.active_connection(path) else {
            return PanelScope::None;
        };
        if active.is_vpn() {
            return PanelScope::Wifi;
        }
        if active.kind == "gsm" || active.kind == "cdma" {
            return PanelScope::Mobile;
        }
        match self
            .nm
            .saved_profile(&active.connection)
            .map(|profile| profile.kind)
        {
            Some(kind) if kind.is_mobile() => PanelScope::Mobile,
            Some(kind) if kind.is_vpn() => PanelScope::Wifi,
            _ => PanelScope::None,
        }
    }

    fn reject_command(&mut self, panel: PanelScope, message: &str) {
        if self.panel_open(panel)
            && let Some(key) = panel.key()
        {
            self.notices.insert(key, message.to_string());
        }
        self.clear_active_request(panel);
    }

    fn translate_command(&mut self, mut cmd: Command) -> Option<Action> {
        let (kind, panel) = match cmd.verb.as_str() {
            "cancel_password" => {
                self.pending_wifi = None;
                self.notices.remove("wifi");
                self.clear_active_request(PanelScope::Wifi);
                return None;
            }
            "set_radio" => {
                let fields = model::decode_token(&cmd.target)?;
                if fields.len() != 2 {
                    return None;
                }
                let owner = std::str::from_utf8(&fields[0]).ok()?;
                let target_name = std::str::from_utf8(&fields[1]).ok()?;
                let target = match target_name {
                    "wifi" => RadioTarget::Wifi,
                    "wwan" => RadioTarget::Wwan,
                    "bluetooth" => RadioTarget::Bluetooth,
                    _ => return None,
                };
                let scope = match target {
                    RadioTarget::Wifi | RadioTarget::Wwan => Scope::NetworkManager,
                    RadioTarget::Bluetooth => Scope::Bluetooth,
                };
                if self.owner(scope) != Some(owner) {
                    return None;
                }
                (
                    ActionKind::SetRadio {
                        target,
                        enabled: cmd.value != 0,
                    },
                    target.panel(),
                )
            }
            "wifi_join" => {
                let fields = model::decode_token(&cmd.target)?;
                if fields.len() != 5 {
                    return None;
                }
                let owner = std::str::from_utf8(&fields[0]).ok()?;
                if self.nm_owner.as_deref() != Some(owner) {
                    return None;
                }
                let path = std::str::from_utf8(&fields[1]).ok()?;
                if path.is_empty() || path.len() > 256 {
                    return None;
                }
                let ssid_bytes = fields[2].clone();
                let secure = match fields[3].as_slice() {
                    b"1" => true,
                    b"0" => false,
                    _ => return None,
                };
                let personal = if fields[4].is_empty() {
                    None
                } else {
                    Some(std::str::from_utf8(&fields[4]).ok()?.to_string())
                };
                let identity = self
                    .nm
                    .wifi_networks
                    .iter()
                    .find(|network| {
                        network.path == path
                            && network.ssid_bytes == ssid_bytes
                            && network.secure == secure
                            && network.personal == personal
                    })
                    .map(|network| network.identity());
                let Some(identity) = identity else {
                    self.pending_wifi = None;
                    self.reject_command(
                        PanelScope::Wifi,
                        "The network is no longer available. Select it again.",
                    );
                    return None;
                };
                self.pending_wifi = None;
                (
                    ActionKind::WifiJoin {
                        ap_path: path.to_string(),
                        identity,
                    },
                    PanelScope::Wifi,
                )
            }
            "wifi_password" => {
                let fields = model::decode_token(&cmd.target)?;
                if fields.len() != 5 {
                    return None;
                }
                let owner = std::str::from_utf8(&fields[0]).ok()?;
                if self.nm_owner.as_deref() != Some(owner) {
                    return None;
                }
                let path = std::str::from_utf8(&fields[1]).ok()?;
                let ssid_bytes = fields[2].clone();
                let secure = match fields[3].as_slice() {
                    b"1" => true,
                    b"0" => false,
                    _ => return None,
                };
                let personal = if fields[4].is_empty() {
                    None
                } else {
                    Some(std::str::from_utf8(&fields[4]).ok()?.to_string())
                };
                // Only accept credential input for the live prompt.
                let expected = self.pending_wifi.take()?;
                if path != expected.ap_path
                    || ssid_bytes != expected.ssid_bytes
                    || secure != expected.secure
                    || personal != expected.personal
                {
                    self.pending_wifi = Some(expected);
                    return None;
                }
                let secret = std::mem::take(&mut cmd.input);
                if secret.is_empty() {
                    self.pending_wifi = Some(expected);
                    self.reject_command(PanelScope::Wifi, "Enter the network password.");
                    return None;
                }
                (
                    ActionKind::WifiPassword {
                        pending: expected,
                        secret,
                    },
                    PanelScope::Wifi,
                )
            }
            "wifi_disconnect" => {
                let fields = model::decode_token(&cmd.target)?;
                if fields.len() != 3 {
                    return None;
                }
                let owner = std::str::from_utf8(&fields[0]).ok()?;
                if self.nm_owner.as_deref() != Some(owner) {
                    return None;
                }
                let device_path = std::str::from_utf8(&fields[1]).ok()?;
                if device_path.len() > 256 {
                    return None;
                }
                let interface_field = std::str::from_utf8(&fields[2]).ok()?;
                let interface = if device_path.is_empty() {
                    if self.nm.wifi_device.as_deref().unwrap_or("") != device_path
                        || !interface_field.is_empty()
                    {
                        return None;
                    }
                    None
                } else {
                    let Some(device) = self
                        .nm
                        .devices
                        .iter()
                        .find(|device| device.path == device_path)
                    else {
                        self.reject_command(
                            PanelScope::Wifi,
                            "The Wi-Fi device changed. Try again.",
                        );
                        return None;
                    };
                    if device.interface != interface_field {
                        self.reject_command(
                            PanelScope::Wifi,
                            "The Wi-Fi device changed. Try again.",
                        );
                        return None;
                    }
                    Some(device.interface.clone()).filter(|value| !value.is_empty())
                };
                (
                    ActionKind::WifiDisconnect {
                        device_path: device_path.to_string(),
                        interface,
                    },
                    PanelScope::Wifi,
                )
            }
            "profile_activate" => {
                let fields = model::decode_token(&cmd.target)?;
                if fields.len() != 3 {
                    return None;
                }
                let owner = std::str::from_utf8(&fields[0]).ok()?;
                if self.nm_owner.as_deref() != Some(owner) {
                    return None;
                }
                let path = std::str::from_utf8(&fields[1]).ok()?;
                let uuid = std::str::from_utf8(&fields[2]).ok()?;
                if path.is_empty() || path.len() > 256 || uuid.is_empty() {
                    return None;
                }
                let profile = self.nm.saved_profile(path)?;
                if profile.uuid != uuid {
                    return None;
                }
                let panel = match profile.kind {
                    kind if kind.is_mobile() => PanelScope::Mobile,
                    kind if kind.is_vpn() => PanelScope::Wifi,
                    _ => PanelScope::None,
                };
                (
                    ActionKind::ProfileActivate {
                        profile_path: path.to_string(),
                        uuid: uuid.to_string(),
                    },
                    panel,
                )
            }
            "profile_deactivate" => {
                let fields = model::decode_token(&cmd.target)?;
                if fields.len() != 4 {
                    return None;
                }
                let owner = std::str::from_utf8(&fields[0]).ok()?;
                if self.nm_owner.as_deref() != Some(owner) {
                    return None;
                }
                let active_path = std::str::from_utf8(&fields[1]).ok()?;
                let token_uuid = std::str::from_utf8(&fields[2]).ok()?;
                let token_connection = std::str::from_utf8(&fields[3]).ok()?;
                if active_path.is_empty() || active_path.len() > 256 {
                    return None;
                }
                let active = self.nm.active_connection(active_path)?;
                let expected_uuid = if !active.uuid.is_empty() {
                    active.uuid.clone()
                } else {
                    self.nm
                        .saved_profile(&active.connection)
                        .map(|profile| profile.uuid.clone())
                        .unwrap_or_default()
                };
                if expected_uuid.is_empty()
                    || token_uuid != expected_uuid
                    || token_connection != active.connection
                {
                    return None;
                }
                let panel = self.panel_for_active(active_path);
                (
                    ActionKind::ProfileDeactivate {
                        active_path: active_path.to_string(),
                        uuid: expected_uuid,
                        connection: active.connection.clone(),
                    },
                    panel,
                )
            }
            "bt_connect" => {
                let fields = model::decode_token(&cmd.target)?;
                if fields.len() != 2 {
                    return None;
                }
                let owner = std::str::from_utf8(&fields[0]).ok()?;
                if self.bt_owner.as_deref() != Some(owner) {
                    return None;
                }
                let mac = std::str::from_utf8(&fields[1]).ok()?;
                if !dbus::valid_mac(mac) {
                    return None;
                }
                (
                    ActionKind::BtConnect {
                        mac: mac.to_string(),
                    },
                    PanelScope::Bluetooth,
                )
            }
            "bt_disconnect" => {
                let fields = model::decode_token(&cmd.target)?;
                if fields.len() != 2 {
                    return None;
                }
                let owner = std::str::from_utf8(&fields[0]).ok()?;
                if self.bt_owner.as_deref() != Some(owner) {
                    return None;
                }
                let mac = std::str::from_utf8(&fields[1]).ok()?;
                if !dbus::valid_mac(mac) {
                    return None;
                }
                (
                    ActionKind::BtDisconnect {
                        mac: mac.to_string(),
                    },
                    PanelScope::Bluetooth,
                )
            }
            "open_settings" => {
                let target = match cmd.target.as_str() {
                    "wifi" => SettingsTarget::Wifi,
                    "mobile" => SettingsTarget::Mobile,
                    "pair" | "bluetooth" => SettingsTarget::Pair,
                    _ => return None,
                };
                (ActionKind::OpenSettings { target }, target.panel())
            }
            _ => return None,
        };
        let binding = match kind.scope() {
            Some(scope) => match self.binding(scope) {
                Some(binding) => Some(binding),
                None => {
                    self.reject_command(panel, &unavailable_message(panel));
                    return None;
                }
            },
            None => None,
        };
        self.next_request_id = self.next_request_id.wrapping_add(1);
        let request_id = self.next_request_id;
        self.set_active_request(panel, request_id);
        Some(Action {
            panel,
            panel_epoch: self.panel_epoch,
            request_id,
            binding,
            kind,
        })
    }

    fn apply_action_done(&mut self, done: ActionDone) -> Vec<Scope> {
        let owner_current = done
            .binding
            .as_ref()
            .is_none_or(|binding| self.owner(binding.scope) == Some(binding.owner.as_str()));
        let epoch_current = done.panel_epoch == self.panel_epoch;
        let request_current = self.request_is_current(done.panel, done.request_id);
        let open = self.panel_open(done.panel);
        let ui_current = owner_current && epoch_current && request_current && open;
        match done.outcome {
            Outcome::Ok {
                refresh,
                clear_pending,
            } => {
                if ui_current {
                    if clear_pending {
                        self.pending_wifi = None;
                    }
                    if let Some(key) = done.panel.key() {
                        self.notices.remove(key);
                    }
                }
                refresh
            }
            Outcome::NeedsPassword { pending } => {
                if ui_current && done.panel == PanelScope::Wifi {
                    self.pending_wifi = Some(pending);
                    self.notices.remove("wifi");
                }
                Vec::new()
            }
            Outcome::Err {
                message,
                restore_pending,
                refresh,
            } => {
                if ui_current {
                    if let Some(key) = done.panel.key() {
                        self.notices.insert(key, message);
                    }
                    if let Some(pending) = restore_pending
                        && done.panel == PanelScope::Wifi
                    {
                        self.pending_wifi = Some(pending);
                    }
                }
                refresh
            }
        }
    }
}

fn unavailable_message(panel: PanelScope) -> String {
    match panel {
        PanelScope::Wifi | PanelScope::Mobile => {
            "NetworkManager unavailable. Open the system settings.".to_string()
        }
        PanelScope::Bluetooth => "Bluetooth unavailable.".to_string(),
        PanelScope::None => "Device service unavailable.".to_string(),
    }
}

fn wipe_secret(secret: String) {
    let mut bytes = secret.into_bytes();
    bytes.fill(0);
    drop(bytes);
}

fn stale_service_outcome(scope: Scope) -> Outcome {
    Outcome::Err {
        message: "The device service changed. Try again.".to_string(),
        restore_pending: None,
        refresh: vec![scope],
    }
}

async fn execute_action(
    conn: Option<Connection>,
    action: Action,
    waiters: &mut Vec<tokio::task::JoinHandle<()>>,
) -> ActionDone {
    let Action {
        panel,
        panel_epoch,
        request_id,
        binding,
        kind,
    } = action;
    let binding_for_done = binding.clone();
    let destination = match &binding {
        Some(binding) => {
            let live_owner = match &conn {
                Some(connection) => {
                    dbus::service_owner(connection, dbus::service_name(binding.scope)).await
                }
                None => None,
            };
            match dbus::checked_destination(&binding.owner, live_owner.as_deref()) {
                Ok(destination) => destination,
                Err(_) => {
                    if let ActionKind::WifiPassword { secret, .. } = kind {
                        wipe_secret(secret);
                    }
                    return ActionDone {
                        panel,
                        panel_epoch,
                        request_id,
                        binding: binding_for_done,
                        outcome: stale_service_outcome(binding.scope),
                    };
                }
            }
        }
        None => "",
    };
    let outcome = match kind {
        ActionKind::OpenSettings { target } => match launch_settings(target, waiters).await {
            Ok(()) => Outcome::Ok {
                refresh: Vec::new(),
                clear_pending: false,
            },
            Err(message) => Outcome::Err {
                message,
                restore_pending: None,
                refresh: Vec::new(),
            },
        },
        ActionKind::WifiPassword { pending, secret } => {
            let Some(connection) = conn else {
                wipe_secret(secret);
                return ActionDone {
                    panel,
                    panel_epoch,
                    request_id,
                    binding: binding_for_done,
                    outcome: Outcome::Err {
                        message: unavailable_message(panel),
                        restore_pending: None,
                        refresh: Vec::new(),
                    },
                };
            };
            match dbus::wifi_password(&connection, destination, &pending, secret).await {
                Ok(()) => Outcome::Ok {
                    refresh: vec![Scope::NetworkManager],
                    clear_pending: true,
                },
                Err(error) => Outcome::Err {
                    message: error.to_string(),
                    restore_pending: Some(pending),
                    refresh: Vec::new(),
                },
            }
        }
        ActionKind::WifiJoin { ap_path, identity } => {
            let Some(connection) = conn else {
                return ActionDone {
                    panel,
                    panel_epoch,
                    request_id,
                    binding: binding_for_done,
                    outcome: Outcome::Err {
                        message: unavailable_message(panel),
                        restore_pending: None,
                        refresh: Vec::new(),
                    },
                };
            };
            match dbus::wifi_join(&connection, destination, &ap_path, &identity).await {
                Ok(dbus::WifiJoinResult::Activated) => Outcome::Ok {
                    refresh: vec![Scope::NetworkManager],
                    clear_pending: true,
                },
                Ok(dbus::WifiJoinResult::NeedsPassword(pending)) => {
                    Outcome::NeedsPassword { pending }
                }
                Err(error) => Outcome::Err {
                    message: error.to_string(),
                    restore_pending: None,
                    refresh: Vec::new(),
                },
            }
        }
        ActionKind::WifiDisconnect {
            device_path,
            interface,
        } => {
            let Some(connection) = conn else {
                return ActionDone {
                    panel,
                    panel_epoch,
                    request_id,
                    binding: binding_for_done,
                    outcome: Outcome::Err {
                        message: unavailable_message(panel),
                        restore_pending: None,
                        refresh: Vec::new(),
                    },
                };
            };
            match dbus::wifi_disconnect(
                &connection,
                destination,
                &device_path,
                interface.as_deref(),
            )
            .await
            {
                Ok(()) => Outcome::Ok {
                    refresh: vec![Scope::NetworkManager],
                    clear_pending: true,
                },
                Err(error) => Outcome::Err {
                    message: error.to_string(),
                    restore_pending: None,
                    refresh: Vec::new(),
                },
            }
        }
        ActionKind::SetRadio { target, enabled } => {
            let Some(connection) = conn else {
                return ActionDone {
                    panel,
                    panel_epoch,
                    request_id,
                    binding: binding_for_done,
                    outcome: Outcome::Err {
                        message: unavailable_message(panel),
                        restore_pending: None,
                        refresh: Vec::new(),
                    },
                };
            };
            let scope = match target {
                RadioTarget::Wifi | RadioTarget::Wwan => Scope::NetworkManager,
                RadioTarget::Bluetooth => Scope::Bluetooth,
            };
            match dbus::set_radio(&connection, destination, target.as_str(), enabled).await {
                Ok(()) => Outcome::Ok {
                    refresh: vec![scope],
                    clear_pending: matches!(target, RadioTarget::Wifi),
                },
                Err(error) => Outcome::Err {
                    message: error.to_string(),
                    restore_pending: None,
                    refresh: vec![scope],
                },
            }
        }
        ActionKind::ProfileActivate { profile_path, uuid } => {
            let Some(connection) = conn else {
                return ActionDone {
                    panel,
                    panel_epoch,
                    request_id,
                    binding: binding_for_done,
                    outcome: Outcome::Err {
                        message: unavailable_message(panel),
                        restore_pending: None,
                        refresh: Vec::new(),
                    },
                };
            };
            match dbus::activate_profile(&connection, destination, &profile_path, &uuid).await {
                Ok(()) => Outcome::Ok {
                    refresh: vec![Scope::NetworkManager],
                    clear_pending: false,
                },
                Err(error) => Outcome::Err {
                    message: error.to_string(),
                    restore_pending: None,
                    refresh: vec![Scope::NetworkManager],
                },
            }
        }
        ActionKind::ProfileDeactivate {
            active_path,
            uuid,
            connection: expected_connection,
        } => {
            let Some(connection) = conn else {
                return ActionDone {
                    panel,
                    panel_epoch,
                    request_id,
                    binding: binding_for_done,
                    outcome: Outcome::Err {
                        message: unavailable_message(panel),
                        restore_pending: None,
                        refresh: Vec::new(),
                    },
                };
            };
            match dbus::deactivate_connection(
                &connection,
                destination,
                &active_path,
                &uuid,
                &expected_connection,
            )
            .await
            {
                Ok(()) => Outcome::Ok {
                    refresh: vec![Scope::NetworkManager],
                    clear_pending: false,
                },
                Err(error) => Outcome::Err {
                    message: error.to_string(),
                    restore_pending: None,
                    refresh: vec![Scope::NetworkManager],
                },
            }
        }
        ActionKind::BtConnect { mac } => {
            let Some(connection) = conn else {
                return ActionDone {
                    panel,
                    panel_epoch,
                    request_id,
                    binding: binding_for_done,
                    outcome: Outcome::Err {
                        message: unavailable_message(panel),
                        restore_pending: None,
                        refresh: Vec::new(),
                    },
                };
            };
            match dbus::bluetooth_connect(&connection, destination, &mac, true).await {
                Ok(()) => Outcome::Ok {
                    refresh: vec![Scope::Bluetooth],
                    clear_pending: false,
                },
                Err(error) => Outcome::Err {
                    message: error.to_string(),
                    restore_pending: None,
                    refresh: vec![Scope::Bluetooth],
                },
            }
        }
        ActionKind::BtDisconnect { mac } => {
            let Some(connection) = conn else {
                return ActionDone {
                    panel,
                    panel_epoch,
                    request_id,
                    binding: binding_for_done,
                    outcome: Outcome::Err {
                        message: unavailable_message(panel),
                        restore_pending: None,
                        refresh: Vec::new(),
                    },
                };
            };
            match dbus::bluetooth_connect(&connection, destination, &mac, false).await {
                Ok(()) => Outcome::Ok {
                    refresh: vec![Scope::Bluetooth],
                    clear_pending: false,
                },
                Err(error) => Outcome::Err {
                    message: error.to_string(),
                    restore_pending: None,
                    refresh: vec![Scope::Bluetooth],
                },
            }
        }
    };
    ActionDone {
        panel,
        panel_epoch,
        request_id,
        binding: binding_for_done,
        outcome,
    }
}

fn settings_launch_spec(
    target: SettingsTarget,
) -> (
    &'static str,
    &'static [&'static str],
    Option<(&'static str, &'static str)>,
) {
    match target {
        SettingsTarget::Wifi => (
            "gnome-control-center",
            &["wifi"],
            Some(("XDG_CURRENT_DESKTOP", "GNOME")),
        ),
        SettingsTarget::Mobile => (
            "gnome-control-center",
            &["wwan"],
            Some(("XDG_CURRENT_DESKTOP", "GNOME")),
        ),
        SettingsTarget::Pair => ("blueman-manager", &[], None),
    }
}

async fn launch_settings(
    target: SettingsTarget,
    waiters: &mut Vec<tokio::task::JoinHandle<()>>,
) -> Result<(), String> {
    waiters.retain(|handle| !handle.is_finished());
    if waiters.len() >= MAX_SETTINGS_LAUNCHES {
        return Err("Too many settings windows are already opening.".to_string());
    }
    let (program, args, environment) = settings_launch_spec(target);
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some((key, value)) = environment {
        command.env(key, value);
    }
    let mut child = command
        .spawn()
        .map_err(|_| format!("Could not open {program}."))?;
    waiters.push(tokio::spawn(async move {
        let _ = child.wait().await;
    }));
    Ok(())
}

async fn action_worker(
    mut rx: mpsc::Receiver<Action>,
    mut conn_rx: watch::Receiver<Option<Connection>>,
    event_tx: mpsc::Sender<Event>,
) {
    let mut waiters: Vec<tokio::task::JoinHandle<()>> = Vec::new();
    while let Some(action) = rx.recv().await {
        let conn = {
            let current = conn_rx.borrow_and_update();
            current.clone()
        };
        let done = execute_action(conn, action, &mut waiters).await;
        if event_tx.send(Event::ActionDone(done)).await.is_err() {
            break;
        }
    }
}

async fn next_message(
    stream: &mut Option<zbus::MessageStream>,
) -> Option<zbus::Result<zbus::Message>> {
    match stream {
        Some(stream) => stream.next().await,
        None => std::future::pending().await,
    }
}

async fn watch_connection(
    conn: &Connection,
    event_tx: &mpsc::Sender<Event>,
    demand_rx: &mut watch::Receiver<Demand>,
) -> bool {
    'outer: loop {
        let demand = *demand_rx.borrow_and_update();
        let any = demand.nm || demand.mm || demand.bt;
        let Ok(owner_rule) = dbus::owner_rule() else {
            return false;
        };
        let Ok(root_rule) = dbus::bluez_root_rule() else {
            return false;
        };
        let Ok(rules) = dbus::signal_rules() else {
            return false;
        };
        let mut rules = rules.into_iter();
        let Some((_, nm_rule)) = rules.next() else {
            return false;
        };
        let Some((_, mm_rule)) = rules.next() else {
            return false;
        };
        let Some((_, bt_rule)) = rules.next() else {
            return false;
        };
        let mut owner_stream = if any {
            match zbus::MessageStream::for_match_rule(owner_rule, conn, Some(SIGNAL_QUEUE)).await {
                Ok(stream) => Some(stream),
                Err(_) => return false,
            }
        } else {
            None
        };
        let mut nm_stream = if demand.nm {
            match zbus::MessageStream::for_match_rule(nm_rule, conn, Some(SIGNAL_QUEUE)).await {
                Ok(stream) => Some(stream),
                Err(_) => return false,
            }
        } else {
            None
        };
        let mut mm_stream = if demand.mm {
            match zbus::MessageStream::for_match_rule(mm_rule, conn, Some(SIGNAL_QUEUE)).await {
                Ok(stream) => Some(stream),
                Err(_) => return false,
            }
        } else {
            None
        };
        let mut bt_stream = if demand.bt {
            match zbus::MessageStream::for_match_rule(bt_rule, conn, Some(SIGNAL_QUEUE)).await {
                Ok(stream) => Some(stream),
                Err(_) => return false,
            }
        } else {
            None
        };
        let mut root_stream = if demand.bt {
            match zbus::MessageStream::for_match_rule(root_rule, conn, Some(SIGNAL_QUEUE)).await {
                Ok(stream) => Some(stream),
                Err(_) => return false,
            }
        } else {
            None
        };
        for scope in Scope::ALL {
            if demand.wants(scope) {
                let owner = dbus::service_owner(conn, dbus::service_name(scope)).await;
                if event_tx.send(Event::Owner { scope, owner }).await.is_err() {
                    return false;
                }
            }
        }
        loop {
            tokio::select! {
                changed = demand_rx.changed() => {
                    match changed {
                        Ok(()) => continue 'outer,
                        Err(_) => return false,
                    }
                }
                message = next_message(&mut nm_stream) => {
                    let Some(Ok(message)) = message else { return false; };
                    if dbus::is_relevant_message(Scope::NetworkManager, &message) {
                        let settings_changed = dbus::is_nm_settings_message(&message);
                        if event_tx
                            .send(Event::Dirty {
                                scope: Scope::NetworkManager,
                                settings_changed,
                            })
                            .await
                            .is_err()
                        {
                            return false;
                        }
                    }
                }
                message = next_message(&mut mm_stream) => {
                    let Some(Ok(message)) = message else { return false; };
                    if dbus::is_relevant_message(Scope::ModemManager, &message)
                        && event_tx
                            .send(Event::Dirty {
                                scope: Scope::ModemManager,
                                settings_changed: false,
                            })
                            .await
                            .is_err()
                    {
                        return false;
                    }
                }
                message = next_message(&mut bt_stream) => {
                    let Some(Ok(message)) = message else { return false; };
                    if dbus::is_relevant_message(Scope::Bluetooth, &message)
                        && event_tx
                            .send(Event::Dirty {
                                scope: Scope::Bluetooth,
                                settings_changed: false,
                            })
                            .await
                            .is_err()
                    {
                        return false;
                    }
                }
                message = next_message(&mut root_stream) => {
                    let Some(Ok(_message)) = message else { return false; };
                    if event_tx
                        .send(Event::Dirty {
                            scope: Scope::Bluetooth,
                            settings_changed: false,
                        })
                        .await
                        .is_err()
                    {
                        return false;
                    }
                }
                message = next_message(&mut owner_stream) => {
                    let Some(Ok(message)) = message else { return false; };
                    if let Some((scope, owner)) = dbus::owner_change(&message)
                        && demand.wants(scope)
                        && event_tx.send(Event::Owner { scope, owner }).await.is_err()
                    {
                        return false;
                    }
                }
            }
        }
    }
}

async fn supervisor(
    conn_tx: watch::Sender<Option<Connection>>,
    event_tx: mpsc::Sender<Event>,
    demand_rx: watch::Receiver<Demand>,
) {
    let mut backoff = Duration::from_millis(500);
    loop {
        if event_tx.is_closed() {
            return;
        }
        let connection =
            match tokio::time::timeout(Duration::from_secs(5), Connection::system()).await {
                Ok(Ok(connection)) => connection,
                _ => {
                    let _ = conn_tx.send(None);
                    if event_tx.is_closed() {
                        return;
                    }
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(30));
                    continue;
                }
            };
        let _ = conn_tx.send(Some(connection.clone()));
        if event_tx.send(Event::Connected).await.is_err() {
            return;
        }
        let started = Instant::now();
        let mut demand_watch = demand_rx.clone();
        let _alive = watch_connection(&connection, &event_tx, &mut demand_watch).await;
        let _ = conn_tx.send(None);
        if event_tx.send(Event::Disconnected).await.is_err() {
            return;
        }
        if started.elapsed() > Duration::from_secs(30) {
            backoff = Duration::from_millis(500);
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

fn schedule_refresh(
    dirty: &mut HashSet<Scope>,
    first_dirty: &mut Option<Instant>,
    flush_at: &mut Option<Instant>,
    scopes: impl IntoIterator<Item = Scope>,
    delay: Duration,
) {
    let now = Instant::now();
    let first = *first_dirty.get_or_insert(now);
    let mut added = false;
    for scope in scopes {
        if dirty.insert(scope) {
            added = true;
        }
    }
    if added || !dirty.is_empty() {
        let target = (now + delay).min(first + DIRTY_MAX_BATCH);
        *flush_at = Some(match *flush_at {
            Some(existing) => existing.min(target),
            None => target,
        });
    }
}

fn bump_scope_generation(generations: &mut HashMap<Scope, u64>, scope: Scope) {
    let entry = generations.entry(scope).or_insert(0);
    *entry = entry.wrapping_add(1);
}

struct RefreshRequest {
    scope: Scope,
    generation: u64,
    owner: String,
    nm_options: Option<dbus::NmFetchOptions>,
    profiles_epoch: u64,
}

fn spawn_refresh(
    request: RefreshRequest,
    conn_rx: &watch::Receiver<Option<Connection>>,
    event_tx: &mpsc::Sender<Event>,
    tasks: &mut JoinSet<()>,
) {
    let conn_rx = conn_rx.clone();
    let event_tx = event_tx.clone();
    tasks.spawn(async move {
        let RefreshRequest {
            scope,
            generation,
            owner,
            nm_options,
            profiles_epoch,
        } = request;
        let result = tokio::time::timeout(QUIT_TIMEOUT, async {
            let connection = { conn_rx.borrow().clone() }.ok_or(())?;
            match scope {
                Scope::NetworkManager => {
                    let options = nm_options.ok_or(())?;
                    dbus::fetch_nm(&connection, &owner, options)
                        .await
                        .map(|fetch| ScopeSnapshot::Nm {
                            fetch,
                            profiles_epoch,
                        })
                        .map_err(|_| ())
                }
                Scope::ModemManager => dbus::fetch_mm(&connection, &owner)
                    .await
                    .map(ScopeSnapshot::Mm)
                    .map_err(|_| ()),
                Scope::Bluetooth => dbus::fetch_bt(&connection, &owner)
                    .await
                    .map(ScopeSnapshot::Bt)
                    .map_err(|_| ()),
            }
        })
        .await;
        let result = match result {
            Ok(result) => result,
            Err(_) => Err(()),
        };
        let _ = event_tx
            .send(Event::Snapshot {
                generation,
                owner: Some(owner),
                scope,
                result,
            })
            .await;
    });
}

fn spawn_speed_sample(
    interfaces: Vec<String>,
    generation: u64,
    event_tx: &mpsc::Sender<Event>,
    tasks: &mut JoinSet<()>,
) {
    let event_tx = event_tx.clone();
    tasks.spawn(async move {
        let counters = tokio::time::timeout(SPEED_READ_TIMEOUT, speed::read_counters(interfaces))
            .await
            .unwrap_or_default();
        let _ = event_tx
            .send(Event::SpeedSample {
                generation,
                counters,
            })
            .await;
    });
}

/// Run the network, Bluetooth and throughput service until the command channel
/// closes. Settings changes and device signals are observed independently.
pub async fn run(mut ctx: Context) {
    let mut settings_rx = ctx.settings.clone();
    let initial_settings = settings_rx.borrow_and_update().clone();
    let mut engine = Engine::new(initial_settings.clone());
    let mut demand = Demand::from_settings(&initial_settings);
    ctx.publish(engine.render());
    if ctx.commands.is_closed() {
        return;
    }

    let (event_tx, mut event_rx) = mpsc::channel::<Event>(EVENT_CHANNEL);
    let (conn_tx, conn_rx) = watch::channel::<Option<Connection>>(None);
    let (demand_tx, demand_rx) = watch::channel(demand);
    let (action_tx, action_rx) = mpsc::channel::<Action>(ACTION_CHANNEL);
    let mut action_tx = Some(action_tx);
    let mut action_worker_handle = Some(tokio::spawn(action_worker(
        action_rx,
        conn_rx.clone(),
        event_tx.clone(),
    )));
    let mut tasks = JoinSet::new();
    tasks.spawn(supervisor(conn_tx, event_tx.clone(), demand_rx));

    let mut settings_open = true;
    let mut scope_generations: HashMap<Scope, u64> =
        Scope::ALL.into_iter().map(|scope| (scope, 0)).collect();
    let mut dirty: HashSet<Scope> = HashSet::new();
    let mut first_dirty: Option<Instant> = None;
    let mut flush_at: Option<Instant> = None;
    let mut in_flight: HashSet<Scope> = HashSet::new();
    let mut safety = tokio::time::interval(SAFETY_REFRESH);
    safety.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    safety.tick().await;

    let mut speed_generation: u64 = 0;
    let mut speed_in_flight = false;
    let mut profile_retry = ProfileRetryGate::new();
    let mut speed_next: Option<Instant> = if demand.speed {
        Some(Instant::now())
    } else {
        None
    };

    loop {
        let flush_deadline = flush_at;
        let speed_deadline = if demand.speed && !speed_in_flight {
            speed_next
        } else {
            None
        };
        let profile_retry_deadline = profile_retry.deadline();
        tokio::select! {
            command = ctx.commands.recv() => {
                let Some(command) = command else {
                    action_tx.take();
                    break;
                };
                if command.service != Service::Network {
                    continue;
                }
                if command.verb == "resume" {
                    engine.resume();
                    for scope in Scope::ALL {
                        bump_scope_generation(&mut scope_generations, scope);
                    }
                    in_flight.clear();
                    dirty.retain(|scope| demand.wants(*scope));
                    dirty.extend(Scope::ALL.into_iter().filter(|scope| demand.wants(*scope)));
                    if demand.speed {
                        speed_generation = speed_generation.wrapping_add(1);
                        speed_next = Some(Instant::now());
                    } else {
                        speed_next = None;
                    }
                    let now = Instant::now();
                    first_dirty = Some(now);
                    flush_at = Some(now);
                    ctx.publish(engine.render());
                    continue;
                }
                if let Some(action) = engine.translate_command(command) {
                    let panel = action.panel();
                    let panel_epoch = action.panel_epoch;
                    let request_id = action.request_id;
                    if let Some(sender) = action_tx.as_ref() {
                        match sender.try_send(action) {
                            Ok(()) => {
                                if let Some(key) = panel.key()
                                    && engine.panel_epoch == panel_epoch
                                    && engine.request_is_current(panel, request_id)
                                {
                                    engine.notices.remove(key);
                                }
                            }
                            Err(mpsc::error::TrySendError::Full(action)) => {
                                drop(action);
                                if engine.panel_open(panel)
                                    && let Some(key) = panel.key()
                                {
                                    engine.notices.insert(
                                        key,
                                        "Too many pending actions. Try again.".to_string(),
                                    );
                                }
                            }
                            Err(mpsc::error::TrySendError::Closed(action)) => {
                                drop(action);
                                if engine.panel_open(panel)
                                    && let Some(key) = panel.key()
                                {
                                    engine.notices.insert(key, unavailable_message(panel));
                                }
                            }
                        }
                    }
                }
                ctx.publish(engine.render());
            }
            changed = settings_rx.changed(), if settings_open => {
                match changed {
                    Ok(()) => {
                        let settings = settings_rx.borrow_and_update().clone();
                        let old_demand = demand;
                        let new_demand = Demand::from_settings(&settings);
                        let speed_changed = engine.update_settings(settings);
                        let demand_changed = new_demand != old_demand;
                        if demand_changed {
                            demand = new_demand;
                            let _ = demand_tx.send(demand);
                            for scope in Scope::ALL {
                                bump_scope_generation(&mut scope_generations, scope);
                            }
                            in_flight.clear();
                            if !old_demand.nm && demand.nm {
                                engine.invalidate_profiles();
                            }
                            dirty.retain(|scope| demand.wants(*scope));
                            if demand.speed && !old_demand.speed {
                                engine.speed.reset();
                                speed_generation = speed_generation.wrapping_add(1);
                                speed_next = Some(Instant::now());
                            } else if !demand.speed {
                                speed_next = None;
                                if old_demand.speed {
                                    speed_generation = speed_generation.wrapping_add(1);
                                }
                            } else if speed_changed {
                                speed_generation = speed_generation.wrapping_add(1);
                                speed_next = Some(Instant::now());
                            }
                            let wanted: Vec<Scope> = Scope::ALL
                                .into_iter()
                                .filter(|scope| demand.wants(*scope))
                                .collect();
                            schedule_refresh(
                                &mut dirty,
                                &mut first_dirty,
                                &mut flush_at,
                                wanted,
                                Duration::ZERO,
                            );
                        } else if demand.speed && speed_changed {
                            speed_generation = speed_generation.wrapping_add(1);
                            speed_next = Some(Instant::now());
                        }
                        ctx.publish(engine.render());
                    }
                    Err(_) => settings_open = false,
                }
            }
            event = event_rx.recv() => {
                let Some(event) = event else { break; };
                match event {
                    Event::Connected => {
                        for scope in Scope::ALL {
                            bump_scope_generation(&mut scope_generations, scope);
                        }
                        in_flight.clear();
                        dirty.clear();
                        first_dirty = None;
                        flush_at = None;
                    }
                    Event::Disconnected => {
                        profile_retry.reset();
                        for scope in Scope::ALL {
                            bump_scope_generation(&mut scope_generations, scope);
                        }
                        in_flight.clear();
                        dirty.clear();
                        first_dirty = None;
                        flush_at = None;
                        engine.mark_disconnected();
                        ctx.publish(engine.render());
                    }
                    Event::Owner { scope, owner } => {
                        let changed = engine.set_owner(scope, owner.clone());
                        if changed {
                            if scope == Scope::NetworkManager {
                                profile_retry.reset();
                            }
                            bump_scope_generation(&mut scope_generations, scope);
                            in_flight.remove(&scope);
                            dirty.remove(&scope);
                            if owner.is_some() && demand.wants(scope) {
                                schedule_refresh(
                                    &mut dirty,
                                    &mut first_dirty,
                                    &mut flush_at,
                                    [scope],
                                    Duration::ZERO,
                                );
                            }
                            ctx.publish(engine.render());
                        }
                    }
                    Event::Dirty { scope, settings_changed } => {
                        if !demand.wants(scope) {
                            continue;
                        }
                        if settings_changed && scope == Scope::NetworkManager {
                            engine.invalidate_profiles();
                        }
                        schedule_refresh(
                            &mut dirty,
                            &mut first_dirty,
                            &mut flush_at,
                            [scope],
                            DIRTY_QUIET,
                        );
                    }
                    Event::Snapshot { generation, owner, scope, result } => {
                        let current_generation =
                            scope_generations.get(&scope).copied().unwrap_or(0);
                        if generation != current_generation
                            || engine.owner(scope) != owner.as_deref()
                        {
                            continue;
                        }
                        in_flight.remove(&scope);
                        let valid_before = engine.profiles.valid;
                        let retry_profiles = match result {
                            Ok(ScopeSnapshot::Nm { fetch, profiles_epoch }) => {
                                engine.apply_nm_fetch(fetch, profiles_epoch)
                            }
                            Ok(ScopeSnapshot::Mm(mm)) => {
                                engine.mm = mm;
                                false
                            }
                            Ok(ScopeSnapshot::Bt(bt)) => {
                                engine.bt = bt;
                                false
                            }
                            Err(()) => {
                                engine.mark_unavailable(scope);
                                scope == Scope::NetworkManager
                            }
                        };
                        if engine.profiles.valid && !valid_before {
                            profile_retry.on_loaded();
                        }
                        if retry_profiles {
                            profile_retry.on_failed(Instant::now());
                        }
                        ctx.publish(engine.render());
                        if !dirty.is_empty() {
                            schedule_refresh(
                                &mut dirty,
                                &mut first_dirty,
                                &mut flush_at,
                                [],
                                Duration::ZERO,
                            );
                        }
                    }
                    Event::ActionDone(done) => {
                        let refresh = engine.apply_action_done(done);
                        ctx.publish(engine.render());
                        if !refresh.is_empty() {
                            schedule_refresh(
                                &mut dirty,
                                &mut first_dirty,
                                &mut flush_at,
                                refresh,
                                Duration::ZERO,
                            );
                        }
                    }
                    Event::SpeedSample { generation, counters } => {
                        speed_in_flight = false;
                        if generation == speed_generation {
                            engine.speed.sample(Instant::now(), counters);
                            ctx.publish(engine.render());
                        } else if demand.speed {
                            speed_next = Some(Instant::now());
                        }
                    }
                }
            }
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(
                flush_deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(3600))
            )), if flush_deadline.is_some() => {
                flush_at = None;
                first_dirty = None;
                let scopes: Vec<Scope> = dirty.iter().copied().collect();
                for scope in scopes {
                    if !demand.wants(scope) {
                        dirty.remove(&scope);
                        continue;
                    }
                    if in_flight.contains(&scope) {
                        continue;
                    }
                    let Some(owner) = engine.owner(scope).map(str::to_owned) else {
                        dirty.remove(&scope);
                        continue;
                    };
                    dirty.remove(&scope);
                    in_flight.insert(scope);
                    let generation = scope_generations.get(&scope).copied().unwrap_or(0);
                    let (nm_options, profiles_epoch) = if scope == Scope::NetworkManager {
                        let fetch_profiles =
                            profiles_due(&engine, demand, &profile_retry, Instant::now());
                        (
                            Some(demand.nm_options(fetch_profiles)),
                            engine.profiles_epoch(),
                        )
                    } else {
                        (None, 0)
                    };
                    spawn_refresh(
                        RefreshRequest {
                            scope,
                            generation,
                            owner,
                            nm_options,
                            profiles_epoch,
                        },
                        &conn_rx,
                        &event_tx,
                        &mut tasks,
                    );
                }
                if !dirty.is_empty() {
                    first_dirty = Some(Instant::now());
                    flush_at = Some(Instant::now() + Duration::from_millis(200));
                }
            }
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(
                speed_deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(3600))
            )), if speed_deadline.is_some() => {
                speed_in_flight = true;
                let ifaces = engine.speed.settings().interfaces.clone();
                spawn_speed_sample(ifaces, speed_generation, &event_tx, &mut tasks);
                speed_next = Some(Instant::now() + engine.speed.settings().interval);
            }
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(
                profile_retry_deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(3600))
            )), if profile_retry_deadline.is_some() => {
                if profile_retry.take_due(Instant::now())
                    && demand.wants(Scope::NetworkManager)
                {
                    let now = Instant::now();
                    dirty.insert(Scope::NetworkManager);
                    first_dirty = Some(now);
                    flush_at = Some(now);
                }
            }
            _ = safety.tick() => {
                let now = Instant::now();
                let wanted: Vec<Scope> = Scope::ALL
                    .into_iter()
                    .filter(|scope| demand.wants(*scope))
                    .collect();
                if !wanted.is_empty() {
                    dirty.extend(wanted);
                    first_dirty = Some(now);
                    flush_at = Some(now);
                }
            }
            Some(_joined) = tasks.join_next(), if !tasks.is_empty() => {}
        }
    }

    // Drain already admitted actions before retiring. Closing the sender lets
    // the action worker finish its inner queue; no new commands are accepted
    // and no prompt state is republished.
    if let Some(sender) = action_tx.take() {
        drop(sender);
    }
    engine.pending_wifi = None;
    if let Some(mut worker) = action_worker_handle.take() {
        let deadline = tokio::time::Instant::now() + DRAIN_TIMEOUT;
        loop {
            tokio::select! {
                biased;
                _ = &mut worker => break,
                _ = tokio::time::sleep_until(deadline) => {
                    worker.abort();
                    let _ = worker.await;
                    break;
                }
                // Keep the bounded event channel drained so admitted action
                // completions cannot back up while the worker finishes.
                event = event_rx.recv() => {
                    if event.is_none() {
                        break;
                    }
                }
            }
        }
    }
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
}

#[cfg(test)]
mod tests {
    use super::model::{ActiveConnection, ProfileKind, SavedProfile, WifiNetwork, sanitize_label};
    use super::*;
    use crate::model::{Action as ModelAction, Config, Row};

    fn settings_epoch(panel: Option<&str>, panel_epoch: u64) -> Settings {
        Settings {
            config: std::sync::Arc::new(Config::default()),
            panel: panel.map(String::from),
            panel_epoch,
        }
    }

    fn settings(panel: Option<&str>) -> Settings {
        settings_epoch(panel, 0)
    }

    fn settings_with_right(right: &[&str], panel: Option<&str>, panel_epoch: u64) -> Settings {
        let mut config = Config::default();
        config.bar.right = right.iter().map(|name| name.to_string()).collect();
        Settings {
            config: std::sync::Arc::new(config),
            panel: panel.map(String::from),
            panel_epoch,
        }
    }

    fn engine_with_owners(panel: Option<&str>, panel_epoch: u64) -> Engine {
        let mut engine = Engine::new(settings_epoch(panel, panel_epoch));
        engine.nm_owner = Some(":1.10".to_string());
        engine.mm_owner = Some(":1.11".to_string());
        engine.bt_owner = Some(":1.12".to_string());
        engine
    }

    fn command(verb: &str, target: &str) -> Command {
        Command::new(Service::Network, verb, target)
    }

    fn token_command(verb: &str, fields: &[&[u8]]) -> Command {
        Command::new(Service::Network, verb, model::encode_token(fields))
    }

    fn radio_command(owner: &str, target: &str) -> Command {
        token_command("set_radio", &[owner.as_bytes(), target.as_bytes()])
    }

    fn join_command(owner: &str, path: &str, ssid: &str, secure: bool, personal: &str) -> Command {
        token_command(
            "wifi_join",
            &[
                owner.as_bytes(),
                path.as_bytes(),
                ssid.as_bytes(),
                if secure { b"1" } else { b"0" },
                personal.as_bytes(),
            ],
        )
    }

    fn password_command(owner: &str, path: &str, ssid: &str, personal: &str) -> Command {
        token_command(
            "wifi_password",
            &[
                owner.as_bytes(),
                path.as_bytes(),
                ssid.as_bytes(),
                b"1",
                personal.as_bytes(),
            ],
        )
    }

    fn profile_command(verb: &str, owner: &str, path: &str, uid: &str) -> Command {
        token_command(verb, &[owner.as_bytes(), path.as_bytes(), uid.as_bytes()])
    }

    fn ap(path: &str, ssid: &str) -> WifiNetwork {
        WifiNetwork {
            path: path.to_string(),
            ssid: ssid.to_string(),
            ssid_bytes: ssid.as_bytes().to_vec(),
            strength: 70,
            frequency: 5180,
            secure: true,
            personal: Some("wpa-psk".into()),
            connected: false,
        }
    }

    fn pending(path: &str, ssid: &str) -> PendingWifi {
        PendingWifi {
            ap_path: path.to_string(),
            ssid: ssid.to_string(),
            ssid_bytes: ssid.as_bytes().to_vec(),
            secure: true,
            personal: Some("wpa-psk".into()),
        }
    }

    fn profile(path: &str, id: &str, uuid: &str, kind: ProfileKind) -> SavedProfile {
        SavedProfile {
            path: path.to_string(),
            id: id.to_string(),
            uuid: uuid.to_string(),
            kind,
            ssid_bytes: vec![],
            has_security: false,
        }
    }

    fn panel_commands(view: &crate::model::View, panel: &str) -> Vec<Command> {
        let mut commands = Vec::new();
        if let Some(panel) = view.panels.get(panel) {
            for row in &panel.rows {
                if let Row::Buttons(items) = row {
                    for item in items {
                        if let ModelAction::Send(command) = &item.left {
                            commands.push(command.clone());
                        }
                    }
                }
            }
        }
        commands
    }

    #[test]
    fn closed_command_channel_exits_without_touching_devices() {
        let (settings_tx, settings_rx) = watch::channel(settings(None));
        let (updates_tx, updates_rx) =
            watch::channel(std::sync::Arc::new(crate::model::View::default()));
        let (commands_tx, commands_rx) = mpsc::channel(4);
        let ctx = Context {
            settings: settings_rx,
            updates: updates_tx,
            commands: commands_rx,
        };
        drop(commands_tx);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(2), run(ctx))
                .await
                .expect("run should exit when the command channel is closed");
        });
        // The initial full view was published before exiting.
        let view = updates_rx.borrow().clone();
        let keys: Vec<&str> = view.items.keys().map(String::as_str).collect();
        assert_eq!(keys, vec!["bluetooth", "network", "speed"]);
        assert!(view.panels.contains_key("network"));
        assert!(!view.panels.contains_key("wifi"));
        assert!(!view.panels.contains_key("mobile"));
        assert!(view.panels.contains_key("bluetooth"));
        drop(settings_tx);
    }

    #[test]
    fn command_translation_validates_targets_and_prompts() {
        let mut engine = engine_with_owners(Some("network"), 1);
        engine.nm.wifi_networks = vec![ap("/org/freedesktop/NetworkManager/AccessPoint/1", "Home")];
        // Invalid radio target ignored.
        assert!(
            engine
                .translate_command(radio_command(":1.10", "bogus").value(1))
                .is_none()
        );
        // Plain path commands are rejected now that rendered targets are tokens.
        assert!(
            engine
                .translate_command(command("set_radio", "wifi"))
                .is_none()
        );
        // Stale owner token is rejected before translation.
        assert!(
            engine
                .translate_command(radio_command(":1.99", "wifi").value(0))
                .is_none()
        );
        // Valid radio toggle carries owner binding and panel epoch.
        let action = engine
            .translate_command(radio_command(":1.10", "wifi").value(0))
            .unwrap();
        assert_eq!(action.panel(), PanelScope::Wifi);
        assert!(engine.panel_open(PanelScope::Wifi));
        assert!(engine.panel_open(PanelScope::Mobile));
        assert!(!engine.panel_open(PanelScope::Bluetooth));
        assert_eq!(action.panel_epoch, 1);
        assert_eq!(
            action.binding.as_ref().map(|b| b.owner.as_str()),
            Some(":1.10")
        );
        // Password is rejected without a live prompt.
        let mut pwd = password_command(
            ":1.10",
            "/org/freedesktop/NetworkManager/AccessPoint/1",
            "Home",
            "wpa-psk",
        );
        pwd.input = "secret".into();
        assert!(engine.translate_command(pwd).is_none());

        // Start a join request and deliver its password prompt.
        let join = engine
            .translate_command(join_command(
                ":1.10",
                "/org/freedesktop/NetworkManager/AccessPoint/1",
                "Home",
                true,
                "wpa-psk",
            ))
            .unwrap();
        let join_epoch = join.panel_epoch;
        let join_id = join.request_id;
        let join_binding = join.binding.clone();
        let expected = match join.kind {
            ActionKind::WifiJoin {
                ap_path, identity, ..
            } => {
                assert_eq!(ap_path, "/org/freedesktop/NetworkManager/AccessPoint/1");
                assert_eq!(identity.ssid_bytes, b"Home");
                assert!(identity.secure);
                assert_eq!(identity.personal.as_deref(), Some("wpa-psk"));
                pending(&ap_path, "Home")
            }
            _ => panic!("expected wifi join action"),
        };
        let refresh = engine.apply_action_done(ActionDone {
            panel: PanelScope::Wifi,
            panel_epoch: join_epoch,
            request_id: join_id,
            binding: join_binding.clone(),
            outcome: Outcome::NeedsPassword {
                pending: expected.clone(),
            },
        });
        assert!(refresh.is_empty());
        assert_eq!(engine.pending_wifi.as_ref(), Some(&expected));

        // Wrong target keeps the prompt and consumes nothing.
        let mut wrong = password_command(
            ":1.10",
            "/org/freedesktop/NetworkManager/AccessPoint/2",
            "Home",
            "wpa-psk",
        );
        wrong.input = "other".into();
        assert!(engine.translate_command(wrong).is_none());
        assert!(engine.pending_wifi.is_some());

        // Empty password keeps the prompt and sets a notice.
        let mut empty = password_command(
            ":1.10",
            "/org/freedesktop/NetworkManager/AccessPoint/1",
            "Home",
            "wpa-psk",
        );
        empty.input = String::new();
        assert!(engine.translate_command(empty).is_none());
        assert!(engine.pending_wifi.is_some());
        assert!(engine.notices.contains_key("wifi"));

        // Correct submission clears pending and carries the secret to the action.
        let mut submit = password_command(
            ":1.10",
            "/org/freedesktop/NetworkManager/AccessPoint/1",
            "Home",
            "wpa-psk",
        );
        submit.input = "hunter2".into();
        let action = engine.translate_command(submit).unwrap();
        assert!(engine.pending_wifi.is_none());
        assert_eq!(
            action.binding.as_ref().map(|b| b.owner.as_str()),
            Some(":1.10")
        );
        match action.kind {
            ActionKind::WifiPassword {
                pending: carried,
                secret,
            } => {
                assert_eq!(carried, expected);
                assert_eq!(secret, "hunter2");
            }
            _ => panic!("expected password action"),
        }
    }

    #[test]
    fn panel_epoch_and_join_ids_ignore_obsolete_prompts_and_notices() {
        let mut engine = engine_with_owners(Some("network"), 1);
        let ap1 = "/org/freedesktop/NetworkManager/AccessPoint/1";
        let ap2 = "/org/freedesktop/NetworkManager/AccessPoint/2";
        engine.nm.wifi_networks = vec![ap(ap1, "Home"), ap(ap2, "Cafe")];

        // Join A and accept its prompt.
        let join_a = engine
            .translate_command(join_command(":1.10", ap1, "Home", true, "wpa-psk"))
            .unwrap();
        let binding = join_a.binding.clone();
        let req_a = join_a.request_id;
        let pending_a = pending(ap1, "Home");
        engine.apply_action_done(ActionDone {
            panel: PanelScope::Wifi,
            panel_epoch: 1,
            request_id: req_a,
            binding: binding.clone(),
            outcome: Outcome::NeedsPassword {
                pending: pending_a.clone(),
            },
        });
        assert_eq!(engine.pending_wifi.as_ref(), Some(&pending_a));

        // Close and reopen the panel: a new epoch discards the old prompt.
        engine.update_settings(settings_epoch(None, 2));
        assert!(engine.pending_wifi.is_none());
        engine.update_settings(settings_epoch(Some("network"), 3));
        // A delayed result from the first epoch must not restore prompt or notice.
        engine.apply_action_done(ActionDone {
            panel: PanelScope::Wifi,
            panel_epoch: 1,
            request_id: req_a,
            binding: binding.clone(),
            outcome: Outcome::NeedsPassword {
                pending: pending_a.clone(),
            },
        });
        assert!(engine.pending_wifi.is_none());
        engine.apply_action_done(ActionDone {
            panel: PanelScope::Wifi,
            panel_epoch: 1,
            request_id: req_a,
            binding: binding.clone(),
            outcome: Outcome::Err {
                message: "obsolete error".into(),
                restore_pending: Some(pending_a.clone()),
                refresh: Vec::new(),
            },
        });
        assert!(engine.notices.is_empty());
        assert!(engine.pending_wifi.is_none());

        // Same epoch, different AP: joining B supersedes prompt for A.
        let join_a2 = engine
            .translate_command(join_command(":1.10", ap1, "Home", true, "wpa-psk"))
            .unwrap();
        let req_a2 = join_a2.request_id;
        let binding_a2 = join_a2.binding.clone();
        engine.apply_action_done(ActionDone {
            panel: PanelScope::Wifi,
            panel_epoch: 3,
            request_id: req_a2,
            binding: binding_a2.clone(),
            outcome: Outcome::NeedsPassword {
                pending: pending_a.clone(),
            },
        });
        assert!(engine.pending_wifi.is_some());
        let join_b = engine
            .translate_command(join_command(":1.10", ap2, "Cafe", true, "wpa-psk"))
            .unwrap();
        let req_b = join_b.request_id;
        let binding_b = join_b.binding.clone();
        assert!(engine.pending_wifi.is_none());
        // Delayed NeedsPassword or error for A is obsolete now.
        engine.apply_action_done(ActionDone {
            panel: PanelScope::Wifi,
            panel_epoch: 3,
            request_id: req_a2,
            binding: binding_a2.clone(),
            outcome: Outcome::NeedsPassword {
                pending: pending_a.clone(),
            },
        });
        assert!(engine.pending_wifi.is_none());
        engine.apply_action_done(ActionDone {
            panel: PanelScope::Wifi,
            panel_epoch: 3,
            request_id: req_a2,
            binding: binding_a2.clone(),
            outcome: Outcome::Err {
                message: "old A error".into(),
                restore_pending: Some(pending_a.clone()),
                refresh: Vec::new(),
            },
        });
        assert!(engine.notices.is_empty());
        // B's prompt is accepted and its password failure restores only B.
        let pending_b = pending(ap2, "Cafe");
        engine.apply_action_done(ActionDone {
            panel: PanelScope::Wifi,
            panel_epoch: 3,
            request_id: req_b,
            binding: binding_b.clone(),
            outcome: Outcome::NeedsPassword {
                pending: pending_b.clone(),
            },
        });
        assert_eq!(engine.pending_wifi.as_ref(), Some(&pending_b));
        let mut submit = password_command(":1.10", ap2, "Cafe", "wpa-psk");
        submit.input = "wrong".into();
        let password = engine.translate_command(submit).unwrap();
        let req_pw = password.request_id;
        let binding_pw = password.binding.clone();
        engine.apply_action_done(ActionDone {
            panel: PanelScope::Wifi,
            panel_epoch: 3,
            request_id: req_pw,
            binding: binding_pw,
            outcome: Outcome::Err {
                message: "Bad password".into(),
                restore_pending: Some(pending_b.clone()),
                refresh: Vec::new(),
            },
        });
        assert_eq!(
            engine.notices.get("wifi").map(String::as_str),
            Some("Bad password")
        );
        assert_eq!(engine.pending_wifi.as_ref(), Some(&pending_b));
    }

    #[test]
    fn closing_or_switching_panels_discards_prompt_and_notice() {
        let mut engine = engine_with_owners(Some("network"), 1);
        let pending_prompt = pending("/org/freedesktop/NetworkManager/AccessPoint/1", "Home");
        engine.pending_wifi = Some(pending_prompt.clone());
        engine.notices.insert("wifi", "Bad password".into());
        engine.update_settings(settings_epoch(None, 2));
        assert!(engine.pending_wifi.is_none());
        assert!(engine.notices.is_empty());

        engine.update_settings(settings_epoch(Some("network"), 3));
        engine.pending_wifi = Some(pending_prompt);
        engine.notices.insert("wifi", "Bad password".into());
        engine.update_settings(settings_epoch(Some("bluetooth"), 4));
        assert!(engine.pending_wifi.is_none());
        assert!(engine.notices.is_empty());

        // A stale prompt result is discarded when the panel is already closed.
        engine.notices.clear();
        engine.pending_wifi = None;
        engine.apply_action_done(ActionDone {
            panel: PanelScope::Wifi,
            panel_epoch: 3,
            request_id: 1,
            binding: None,
            outcome: Outcome::NeedsPassword {
                pending: pending("/org/freedesktop/NetworkManager/AccessPoint/1", "Home"),
            },
        });
        assert!(engine.pending_wifi.is_none());
    }

    #[test]
    fn translation_limits_and_panel_inference() {
        let mut engine = engine_with_owners(Some("network"), 0);
        assert!(engine.panel_open(PanelScope::Wifi));
        assert!(engine.panel_open(PanelScope::Mobile));
        assert!(!engine.panel_open(PanelScope::Bluetooth));
        assert!(engine.translate_command(command("wifi_join", "")).is_none());
        assert!(
            engine
                .translate_command(token_command("bt_connect", &[b":1.12", b"not-a-mac"]))
                .is_none()
        );

        engine.nm.saved_profiles = vec![
            profile(
                "/org/freedesktop/NetworkManager/Settings/1",
                "SIM",
                "u1",
                ProfileKind::Gsm,
            ),
            profile(
                "/org/freedesktop/NetworkManager/Settings/2",
                "VPN",
                "u2",
                ProfileKind::Vpn,
            ),
        ];
        let mobile = engine
            .translate_command(profile_command(
                "profile_activate",
                ":1.10",
                "/org/freedesktop/NetworkManager/Settings/1",
                "u1",
            ))
            .unwrap();
        assert_eq!(mobile.panel(), PanelScope::Mobile);
        assert!(matches!(
            &mobile.kind,
            ActionKind::ProfileActivate { uuid, .. } if uuid == "u1"
        ));
        assert_eq!(
            mobile.binding.as_ref().map(|b| b.owner.as_str()),
            Some(":1.10")
        );
        let vpn = engine
            .translate_command(profile_command(
                "profile_activate",
                ":1.10",
                "/org/freedesktop/NetworkManager/Settings/2",
                "u2",
            ))
            .unwrap();
        assert_eq!(vpn.panel(), PanelScope::Wifi);

        let wifi_settings = engine
            .translate_command(command("open_settings", "wifi"))
            .unwrap();
        assert_eq!(wifi_settings.panel(), PanelScope::Wifi);
        assert!(wifi_settings.binding.is_none());
        let mobile_settings = engine
            .translate_command(command("open_settings", "mobile"))
            .unwrap();
        assert_eq!(mobile_settings.panel(), PanelScope::Mobile);
        assert!(mobile_settings.binding.is_none());
        let open = engine
            .translate_command(command("open_settings", "pair"))
            .unwrap();
        assert_eq!(open.panel(), PanelScope::Bluetooth);
        assert!(open.binding.is_none());
        assert!(
            engine
                .translate_command(command("open_settings", "shell"))
                .is_none()
        );
    }

    #[test]
    fn owner_change_invalidates_profiles_and_rejects_stale_actions() {
        let mut engine = engine_with_owners(Some("network"), 1);
        let path = "/org/freedesktop/NetworkManager/Settings/7";
        engine.nm.saved_profiles = vec![profile(path, "SIM", "uuid-old", ProfileKind::Gsm)];
        let old_action = engine
            .translate_command(profile_command(
                "profile_activate",
                ":1.10",
                path,
                "uuid-old",
            ))
            .unwrap();
        let old_epoch = old_action.panel_epoch;
        let old_request = old_action.request_id;
        let old_binding = old_action.binding.clone();
        let old_panel = old_action.panel();
        assert!(matches!(
            &old_action.kind,
            ActionKind::ProfileActivate { uuid, .. } if uuid == "uuid-old"
        ));

        // Service restart: new unique owner invalidates the old snapshot and cache.
        assert!(engine.set_owner(Scope::NetworkManager, Some(":1.20".into())));
        assert!(!engine.nm.available);
        assert!(engine.nm.saved_profiles.is_empty());
        assert!(engine.profiles.should_fetch(true));
        assert!(engine.binding(Scope::NetworkManager).is_some());
        assert_eq!(
            engine.binding(Scope::NetworkManager).map(|b| b.owner),
            Some(":1.20".to_string())
        );
        // Recycled profile path now carries a different UUID.
        engine.nm.available = true;
        engine.nm.saved_profiles = vec![profile(path, "New", "uuid-new", ProfileKind::Gsm)];
        let new_action = engine
            .translate_command(profile_command(
                "profile_activate",
                ":1.20",
                path,
                "uuid-new",
            ))
            .unwrap();
        assert!(matches!(
            &new_action.kind,
            ActionKind::ProfileActivate { uuid, .. } if uuid == "uuid-new"
        ));
        assert_eq!(
            new_action.binding.as_ref().map(|b| b.owner.as_str()),
            Some(":1.20")
        );

        // Even if a delayed result still matches the old request slot, its old
        // owner binding is rejected and cannot create a notice.
        engine.set_active_request(old_panel, old_request);
        engine.notices.clear();
        engine.apply_action_done(ActionDone {
            panel: old_panel,
            panel_epoch: old_epoch,
            request_id: old_request,
            binding: old_binding,
            outcome: Outcome::Err {
                message: "stale service error".into(),
                restore_pending: None,
                refresh: Vec::new(),
            },
        });
        assert!(engine.notices.is_empty());
    }

    #[test]
    fn demand_gates_scopes_panels_and_speed() {
        let speed_only = Demand::from_settings(&settings_with_right(&["speed"], None, 0));
        assert!(speed_only.speed);
        assert!(!speed_only.nm && !speed_only.mm && !speed_only.bt);
        assert!(!speed_only.needs_profiles());
        let options = speed_only.nm_options(false);
        assert!(!options.devices);
        assert!(!options.active_wifi);
        assert!(!options.wifi_list);
        assert!(!options.profiles);
        assert!(!options.active_connections);

        let bar = Demand::from_settings(&settings_with_right(&["network"], None, 0));
        assert!(bar.nm && bar.mm && !bar.bt && !bar.speed);
        assert!(!bar.needs_profiles());
        let options = bar.nm_options(bar.needs_profiles());
        assert!(options.devices && options.active_wifi && options.active_connections);
        // Bar item reads only the active AP and never rescans saved profiles.
        assert!(!options.wifi_list && !options.profiles);

        let network = Demand::from_settings(&settings_with_right(&[], Some("network"), 0));
        assert!(network.nm && network.mm && !network.bt);
        assert!(network.network_panel && !network.main_panel);
        assert!(network.needs_profiles());
        let options = network.nm_options(network.needs_profiles());
        assert!(
            options.devices
                && options.wifi_list
                && options.profiles
                && options.active_wifi
                && options.active_connections
        );
        // Legacy panel names resolve to the same combined panel demand.
        for legacy in ["wifi", "mobile"] {
            assert_eq!(
                Demand::from_settings(&settings_with_right(&[], Some(legacy), 0)),
                network
            );
        }

        let bluetooth_panel =
            Demand::from_settings(&settings_with_right(&[], Some("bluetooth"), 0));
        assert!(!bluetooth_panel.nm && !bluetooth_panel.mm && bluetooth_panel.bt);
        assert!(!bluetooth_panel.speed);

        let main = Demand::from_settings(&settings_with_right(&[], Some("main"), 0));
        assert!(main.nm && main.mm && main.bt);
        assert!(main.needs_profiles());
        let options = main.nm_options(main.needs_profiles());
        assert!(options.wifi_list && options.profiles && options.devices);
    }

    #[test]
    fn saved_profile_cache_avoids_repeated_rescans() {
        let mut engine = engine_with_owners(Some("network"), 0);
        let wifi_demand = Demand::from_settings(&settings_epoch(Some("network"), 0));
        let mut profile_list_calls = 0;
        // Several AP signal refreshes reuse the cached catalog.
        for _ in 0..5 {
            if engine.should_fetch_profiles(wifi_demand) {
                profile_list_calls += 1;
                let epoch = engine.profiles_epoch();
                engine.profiles.mark_loaded(epoch);
            }
        }
        assert_eq!(profile_list_calls, 1);
        // A NetworkManager settings change invalidates once.
        engine.invalidate_profiles();
        for _ in 0..3 {
            if engine.should_fetch_profiles(wifi_demand) {
                profile_list_calls += 1;
                let epoch = engine.profiles_epoch();
                engine.profiles.mark_loaded(epoch);
            }
        }
        assert_eq!(profile_list_calls, 2);

        // Bar-only demand never asks for saved profiles.
        engine.invalidate_profiles();
        let bar_demand = Demand::from_settings(&settings_with_right(&["network"], None, 0));
        assert!(!engine.should_fetch_profiles(bar_demand));

        // Cached profiles survive a fetch that did not request them.
        let cached = profile(
            "/org/freedesktop/NetworkManager/Settings/1",
            "VPN",
            "uuid-1",
            ProfileKind::Vpn,
        );
        engine.profiles = ProfileCache {
            valid: true,
            epoch: 4,
        };
        engine.nm.saved_profiles = vec![cached.clone()];
        engine.apply_nm_fetch(
            dbus::NmFetchResult {
                state: NmState {
                    available: true,
                    ..NmState::default()
                },
                profiles: dbus::ProfileFetch::NotRequested,
            },
            4,
        );
        assert_eq!(engine.nm.saved_profiles, vec![cached.clone()]);

        // A response started before invalidation cannot install stale profiles.
        engine.invalidate_profiles();
        let stale_epoch = engine.profiles_epoch();
        engine.invalidate_profiles();
        let newer = profile(
            "/org/freedesktop/NetworkManager/Settings/1",
            "New",
            "uuid-2",
            ProfileKind::Vpn,
        );
        engine.apply_nm_fetch(
            dbus::NmFetchResult {
                state: NmState {
                    available: true,
                    ..NmState::default()
                },
                profiles: dbus::ProfileFetch::Loaded(dbus::ProfileCatalog {
                    profiles: vec![newer],
                    complete: true,
                }),
            },
            stale_epoch,
        );
        assert!(engine.nm.saved_profiles.is_empty());
        assert!(engine.profiles.should_fetch(true));
    }

    #[test]
    fn rendered_profile_tokens_reject_replacement_before_translate() {
        let path = "/org/freedesktop/NetworkManager/Settings/7";
        let active_path = "/org/freedesktop/NetworkManager/ActiveConnection/9";
        let mut engine = engine_with_owners(Some("network"), 1);
        engine.nm.available = true;
        engine.nm.wwan_enabled = Some(true);
        engine.nm.saved_profiles = vec![profile(path, "SIM", "uuid-old", ProfileKind::Gsm)];

        // Command rendered from a view bound to the old owner.
        let old_command = panel_commands(&engine.render(), "network")
            .into_iter()
            .find(|command| command.verb == "profile_activate")
            .expect("rendered activate command");

        // NM restarts and reuses the same profile path before the click is translated.
        assert!(engine.set_owner(Scope::NetworkManager, Some(":1.20".into())));
        engine.nm.available = true;
        engine.nm.wwan_enabled = Some(true);
        engine.nm.saved_profiles = vec![profile(path, "SIM", "uuid-old", ProfileKind::Gsm)];
        assert!(engine.translate_command(old_command).is_none());

        // Same owner reuses the path for a different profile UUID.
        let current_command = panel_commands(&engine.render(), "network")
            .into_iter()
            .find(|command| command.verb == "profile_activate")
            .expect("current activate command");
        engine.nm.saved_profiles = vec![profile(path, "New", "uuid-new", ProfileKind::Gsm)];
        assert!(engine.translate_command(current_command).is_none());

        // A command rendered from the new snapshot translates normally.
        let fresh_command = panel_commands(&engine.render(), "network")
            .into_iter()
            .find(|command| command.verb == "profile_activate")
            .expect("fresh activate command");
        let action = engine.translate_command(fresh_command).unwrap();
        assert!(matches!(
            &action.kind,
            ActionKind::ProfileActivate { uuid, .. } if uuid == "uuid-new"
        ));

        // Same test for an active connection path reused by the replacement NM.
        engine.nm.active_connections = vec![ActiveConnection {
            path: active_path.to_string(),
            id: "SIM".into(),
            kind: "gsm".into(),
            state: model::NM_ACTIVE_STATE_ACTIVATED,
            connection: path.to_string(),
            uuid: "uuid-old".into(),
            vpn: false,
            devices: vec![],
        }];
        let old_deactivate = panel_commands(&engine.render(), "network")
            .into_iter()
            .find(|command| command.verb == "profile_deactivate")
            .expect("rendered deactivate command");
        engine.nm.active_connections[0].uuid = "uuid-new".into();
        assert!(engine.translate_command(old_deactivate).is_none());
        let fresh_deactivate = panel_commands(&engine.render(), "network")
            .into_iter()
            .find(|command| command.verb == "profile_deactivate")
            .expect("fresh deactivate command");
        let action = engine.translate_command(fresh_deactivate).unwrap();
        assert!(matches!(
            &action.kind,
            ActionKind::ProfileDeactivate { uuid, .. } if uuid == "uuid-new"
        ));
    }

    #[test]
    fn failed_profile_fetch_is_not_cached_and_requests_retry() {
        let mut engine = engine_with_owners(Some("network"), 0);
        let epoch = engine.profiles_epoch();
        let state = || NmState {
            available: true,
            ..NmState::default()
        };
        let retry = engine.apply_nm_fetch(
            dbus::NmFetchResult {
                state: state(),
                profiles: dbus::ProfileFetch::Failed,
            },
            epoch,
        );
        assert!(retry);
        assert!(!engine.profiles.valid);
        assert!(engine.profiles.should_fetch(true));

        // A second failure is still incomplete and still requests retry.
        let retry = engine.apply_nm_fetch(
            dbus::NmFetchResult {
                state: state(),
                profiles: dbus::ProfileFetch::Failed,
            },
            epoch,
        );
        assert!(retry);
        assert!(!engine.profiles.valid);

        let cached = profile(
            "/org/freedesktop/NetworkManager/Settings/1",
            "VPN",
            "uuid-1",
            ProfileKind::Vpn,
        );
        let retry = engine.apply_nm_fetch(
            dbus::NmFetchResult {
                state: state(),
                profiles: dbus::ProfileFetch::Loaded(dbus::ProfileCatalog {
                    profiles: vec![cached.clone()],
                    complete: true,
                }),
            },
            epoch,
        );
        assert!(!retry);
        assert!(engine.profiles.valid);
        assert!(!engine.profiles.should_fetch(true));
        assert_eq!(engine.nm.saved_profiles, vec![cached]);
    }

    #[test]
    fn disabled_panel_rules_and_resume_reset_state() {
        let mut engine = engine_with_owners(Some("network"), 0);
        engine.pending_wifi = Some(pending(
            "/org/freedesktop/NetworkManager/AccessPoint/1",
            "Home",
        ));
        engine.notices.insert("wifi", "Error".into());
        engine.set_active_request(PanelScope::Wifi, 1);
        engine.resume();
        assert!(engine.pending_wifi.is_none());
        assert!(engine.notices.is_empty());
        assert!(engine.active_requests.is_empty());
        // View publishes the combined network panel and no legacy panels.
        let view = engine.render();
        assert_eq!(view.items.len(), 3);
        assert_eq!(view.panels.len(), 2);
        assert!(view.panels.contains_key("network"));
        assert!(view.panels.contains_key("bluetooth"));
        assert!(!view.panels.contains_key("wifi"));
        assert!(!view.panels.contains_key("mobile"));
    }

    #[test]
    fn unavailable_bluetooth_panel_open_blueman_translates_without_service() {
        // No BlueZ owner and an unavailable Bluetooth snapshot.
        let mut engine = Engine::new(settings(Some("bluetooth")));
        let view = engine.render();
        let panel = view.panels.get("bluetooth").expect("bluetooth panel");
        let button = panel
            .rows
            .iter()
            .find_map(|row| match row {
                Row::Buttons(items) => items.iter().find(|item| item.text == "Open Blueman"),
                _ => None,
            })
            .expect("Open Blueman button");
        let ModelAction::Send(command) = &button.left else {
            panic!("Open Blueman must remain clickable");
        };
        let action = engine.translate_command(command.clone()).unwrap();
        assert_eq!(action.panel(), PanelScope::Bluetooth);
        assert!(action.binding.is_none());
        assert!(matches!(
            action.kind,
            ActionKind::OpenSettings {
                target: SettingsTarget::Pair
            }
        ));

        // The open_settings Pair path still targets blueman-manager.
        let (program, args, environment) = settings_launch_spec(SettingsTarget::Pair);
        assert_eq!(program, "blueman-manager");
        assert!(args.is_empty());
        assert!(environment.is_none());
    }

    #[test]
    fn combined_panel_password_prompt_isolated_from_mobile_actions_and_errors() {
        let mut engine = engine_with_owners(Some("network"), 1);
        let path = "/org/freedesktop/NetworkManager/AccessPoint/1";
        engine.nm.available = true;
        engine.nm.wireless_enabled = Some(true);
        engine.nm.wwan_enabled = Some(true);
        engine.nm.wifi_networks = vec![ap(path, "Home")];

        let join = engine
            .translate_command(join_command(":1.10", path, "Home", true, "wpa-psk"))
            .unwrap();
        assert_eq!(join.panel(), PanelScope::Wifi);
        let join_epoch = join.panel_epoch;
        let join_request = join.request_id;
        let join_binding = join.binding.clone();
        let expected = pending(path, "Home");
        let refresh = engine.apply_action_done(ActionDone {
            panel: PanelScope::Wifi,
            panel_epoch: join_epoch,
            request_id: join_request,
            binding: join_binding.clone(),
            outcome: Outcome::NeedsPassword {
                pending: expected.clone(),
            },
        });
        assert!(refresh.is_empty());
        assert_eq!(engine.pending_wifi.as_ref(), Some(&expected));

        // A mobile action is a distinct scope: it does not displace the live
        // Wi-Fi prompt or its in-flight request.
        let mobile = engine
            .translate_command(radio_command(":1.10", "wwan").value(0))
            .unwrap();
        assert_eq!(mobile.panel(), PanelScope::Mobile);
        let mobile_epoch = mobile.panel_epoch;
        let mobile_request = mobile.request_id;
        let mobile_binding = mobile.binding.clone();
        assert!(engine.request_is_current(PanelScope::Wifi, join_request));
        assert!(engine.request_is_current(PanelScope::Mobile, mobile_request));
        engine.apply_action_done(ActionDone {
            panel: PanelScope::Mobile,
            panel_epoch: mobile_epoch,
            request_id: mobile_request,
            binding: mobile_binding.clone(),
            outcome: Outcome::Ok {
                refresh: vec![Scope::NetworkManager],
                clear_pending: false,
            },
        });
        assert_eq!(engine.pending_wifi.as_ref(), Some(&expected));

        let view = engine.render();
        let panel = view.panels.get("network").expect("combined network panel");
        assert_eq!(panel.title, "Network");
        assert_eq!(panel.radio, None);
        let mut submit = panel
            .rows
            .iter()
            .find_map(|row| match row {
                Row::Password { label, submit } => {
                    assert_eq!(label, "Password for Home");
                    Some(submit.clone())
                }
                _ => None,
            })
            .expect("password prompt in combined panel");
        let cancel = panel
            .rows
            .iter()
            .find_map(|row| match row {
                Row::Buttons(items) => items
                    .iter()
                    .find(|item| item.id == "wifi-password-cancel")
                    .map(|item| item.left.clone()),
                _ => None,
            })
            .expect("password cancel in combined panel");
        let ModelAction::Send(cancel_command) = cancel else {
            panic!("cancel must send a command");
        };
        assert_eq!(cancel_command.verb, "cancel_password");

        // Errors stay separate per action scope and both remain visible.
        engine.apply_action_done(ActionDone {
            panel: PanelScope::Wifi,
            panel_epoch: join_epoch,
            request_id: join_request,
            binding: join_binding,
            outcome: Outcome::Err {
                message: "Wi-Fi error".into(),
                restore_pending: None,
                refresh: Vec::new(),
            },
        });
        engine.apply_action_done(ActionDone {
            panel: PanelScope::Mobile,
            panel_epoch: mobile_epoch,
            request_id: mobile_request,
            binding: mobile_binding,
            outcome: Outcome::Err {
                message: "Mobile error".into(),
                restore_pending: None,
                refresh: Vec::new(),
            },
        });
        assert_eq!(
            engine.notices.get("wifi").map(String::as_str),
            Some("Wi-Fi error")
        );
        assert_eq!(
            engine.notices.get("mobile").map(String::as_str),
            Some("Mobile error")
        );
        let view = engine.render();
        let panel = view.panels.get("network").expect("combined network panel");
        assert!(
            panel
                .rows
                .iter()
                .any(|row| matches!(row, Row::Text(text) if text == "Wi-Fi error"))
        );
        assert!(
            panel
                .rows
                .iter()
                .any(|row| matches!(row, Row::Text(text) if text == "Mobile error"))
        );

        // Submitting the rendered password command carries the secret and is
        // accepted on the combined panel; success clears only the Wi-Fi notice.
        submit.input = "hunter2".into();
        let password = engine.translate_command(submit).unwrap();
        assert_eq!(password.panel(), PanelScope::Wifi);
        let password_epoch = password.panel_epoch;
        let password_request = password.request_id;
        let password_binding = password.binding.clone();
        assert!(engine.pending_wifi.is_none());
        match password.kind {
            ActionKind::WifiPassword {
                pending: carried,
                secret,
            } => {
                assert_eq!(carried, expected);
                assert_eq!(secret, "hunter2");
            }
            _ => panic!("expected password action"),
        }
        engine.apply_action_done(ActionDone {
            panel: PanelScope::Wifi,
            panel_epoch: password_epoch,
            request_id: password_request,
            binding: password_binding,
            outcome: Outcome::Ok {
                refresh: vec![Scope::NetworkManager],
                clear_pending: true,
            },
        });
        assert!(engine.pending_wifi.is_none());
        assert!(!engine.notices.contains_key("wifi"));
        assert_eq!(
            engine.notices.get("mobile").map(String::as_str),
            Some("Mobile error")
        );

        // Cancel from the combined panel clears the prompt and Wi-Fi notice
        // without touching mobile state.
        engine.pending_wifi = Some(expected);
        engine.notices.insert("wifi", "Bad password".into());
        assert!(engine.translate_command(cancel_command).is_none());
        assert!(engine.pending_wifi.is_none());
        assert!(!engine.notices.contains_key("wifi"));
        assert_eq!(
            engine.notices.get("mobile").map(String::as_str),
            Some("Mobile error")
        );
    }

    #[test]
    fn model_actions_are_send_and_view_is_stable() {
        fn assert_send<T: Send>() {}
        assert_send::<Engine>();
        let engine = Engine::new(settings(None));
        let _view = engine.render();
        let _ = ModelAction::None;
        let _ = WifiNetwork::default();
        let _ = sanitize_label("a\nb");
    }

    #[test]
    fn run_future_is_send() {
        fn assert_send<T: Send>(_: T) {}
        let (_settings_tx, settings_rx) = watch::channel(settings(None));
        let (_updates_tx, updates_rx) =
            watch::channel(std::sync::Arc::new(crate::model::View::default()));
        let (_commands_tx, commands_rx) = mpsc::channel(1);
        let ctx = Context {
            settings: settings_rx,
            updates: _updates_tx.clone(),
            commands: commands_rx,
        };
        assert_send(run(ctx));
        drop(updates_rx);
    }

    #[test]
    fn profile_backoff_gates_profiles_while_other_refreshes_continue() {
        let mut engine = engine_with_owners(Some("network"), 0);
        let demand = Demand::from_settings(&settings_epoch(Some("network"), 0));
        let mut gate = ProfileRetryGate::new();
        let t0 = Instant::now();
        assert!(profiles_due(&engine, demand, &gate, t0));
        gate.on_failed(t0);

        // Repeated Strength/AP refresh signals inside the backoff window update
        // state without retrying the invalid profile catalog.
        for step in 1..=5 {
            let now = t0 + Duration::from_millis(step * 50);
            assert!(!profiles_due(&engine, demand, &gate, now));
            let retry = engine.apply_nm_fetch(
                dbus::NmFetchResult {
                    state: NmState {
                        available: true,
                        wireless_enabled: Some(true),
                        ..NmState::default()
                    },
                    profiles: dbus::ProfileFetch::NotRequested,
                },
                engine.profiles_epoch(),
            );
            assert!(!retry);
            assert!(!engine.profiles.valid);
        }

        let deadline = gate.deadline().expect("retry deadline");
        assert!(deadline > t0 + Duration::from_millis(450));
        assert!(profiles_due(&engine, demand, &gate, deadline));
        assert!(gate.take_due(deadline));
        assert!(profiles_due(&engine, demand, &gate, deadline));

        engine.profiles.mark_loaded(engine.profiles_epoch());
        gate.on_loaded();
        assert!(!profiles_due(&engine, demand, &gate, deadline));

        engine.invalidate_profiles();
        assert!(profiles_due(&engine, demand, &gate, deadline));
    }

    const DRAIN_TEST_NAME: &str =
        "network::tests::queued_actions_drain_after_panel_blur_and_command_close";
    const DRAIN_CHILD_MARKER: &str = "ONINIRI_NETWORK_DRAIN_CHILD";

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn queued_actions_drain_after_panel_blur_and_command_close() {
        if std::env::var_os(DRAIN_CHILD_MARKER).is_some() {
            queued_actions_drain_child().await;
            return;
        }
        use super::dbus::test_support::BusGuard;

        // The parent owns the private bus and spawns this exact test in a
        // child process with only the child's environment pointing at it.
        let (_guard, address) = BusGuard::start();
        let exe = std::env::current_exe().expect("current test executable");
        let mut command = tokio::process::Command::new(exe);
        command
            .arg("--exact")
            .arg(DRAIN_TEST_NAME)
            .arg("--test-threads=1")
            .env(DRAIN_CHILD_MARKER, "1")
            .env("DBUS_SYSTEM_BUS_ADDRESS", &address)
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .kill_on_drop(true);
        let output = tokio::time::timeout(Duration::from_secs(20), command.output())
            .await
            .expect("drain child timed out")
            .expect("run drain child");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "drain child failed\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(
            stdout.contains("running 1 test"),
            "child must execute exactly one test:\n{stdout}\n{stderr}"
        );
        assert!(
            stdout.contains(&format!("test {DRAIN_TEST_NAME} ... ok")),
            "child did not execute the exact drain test:\n{stdout}\n{stderr}"
        );
        assert!(
            stdout.contains("1 passed") && stdout.contains("0 failed"),
            "unexpected child test summary:\n{stdout}\n{stderr}"
        );
    }

    async fn queued_actions_drain_child() {
        use super::dbus::test_support::{FakeNmManager, FakeNmSettings};

        let address = std::env::var("DBUS_SYSTEM_BUS_ADDRESS")
            .expect("parent must pass the private bus address");
        assert!(
            address.starts_with("unix:path=")
                && !address.contains("/run/dbus")
                && !address.contains("/var/run/dbus"),
            "refusing to use a non-private bus address: {address}"
        );
        let writes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let old = zbus::connection::Builder::address(address.as_str())
            .unwrap()
            .name(dbus::NM_SERVICE)
            .unwrap()
            .serve_at(
                dbus::NM_PATH,
                FakeNmManager::with_writes(
                    Vec::new(),
                    writes.clone(),
                    Some(Duration::from_millis(80)),
                ),
            )
            .unwrap()
            .serve_at(dbus::NM_SETTINGS_PATH, FakeNmSettings)
            .unwrap()
            .build()
            .await
            .unwrap();
        let owner = old.unique_name().unwrap().to_string();

        // Panel-only demand: no bar modules, only the open combined network panel.
        let (settings_tx, settings_rx) =
            watch::channel(settings_with_right(&[], Some("network"), 1));
        let (updates_tx, mut updates_rx) =
            watch::channel(std::sync::Arc::new(crate::model::View::default()));
        let (commands_tx, commands_rx) = mpsc::channel(8);
        let ctx = Context {
            settings: settings_rx,
            updates: updates_tx,
            commands: commands_rx,
        };
        let handle = tokio::spawn(run(ctx));

        // Wait until the owner-bound initial snapshot is published.
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let ready = updates_rx
                    .borrow()
                    .panels
                    .get("network")
                    .is_some_and(|panel| {
                        panel
                            .rows
                            .iter()
                            .find_map(|row| match row {
                                Row::Buttons(items) => {
                                    items.iter().find(|item| item.id == "wifi-radio")
                                }
                                _ => None,
                            })
                            .is_some_and(|item| item.indicator == Some(crate::model::Indicator::On))
                    });
                if ready {
                    break;
                }
                updates_rx.changed().await.unwrap();
            }
        })
        .await
        .expect("initial combined network panel snapshot");

        let radio = |value: i32| {
            Command::new(
                Service::Network,
                "set_radio",
                model::encode_token(&[owner.as_bytes(), b"wifi"]),
            )
            .value(value)
        };
        // Admit two writes, then close the active panel (panel-only demand
        // drops to zero) and close the command channel.
        commands_tx.send(radio(0)).await.unwrap();
        commands_tx.send(radio(1)).await.unwrap();
        settings_tx
            .send(settings_with_right(&[], None, 2))
            .expect("settings watcher");
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(commands_tx);

        tokio::time::timeout(Duration::from_secs(6), handle)
            .await
            .expect("run should drain admitted writes within the deadline")
            .unwrap();
        assert_eq!(*writes.lock().unwrap(), vec![false, true]);
    }
}
