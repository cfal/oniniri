//! Plain state and view construction for network, Bluetooth and throughput.
//! Nothing here touches D-Bus or GPUI, so panels and tooltips are testable.

use std::collections::BTreeMap;

use crate::model::{Action, Command, Icon, Indicator, Item, Panel, Row, Service, View};

use super::speed::{SpeedRates, format_speed};

pub const QUICK_SETTINGS_PANEL: &str = "main";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Scope {
    NetworkManager,
    ModemManager,
    Bluetooth,
}

impl Scope {
    pub const ALL: [Scope; 3] = [Scope::NetworkManager, Scope::ModemManager, Scope::Bluetooth];
}

pub const NM_DEVICE_ETHERNET: u32 = 1;
pub const NM_DEVICE_WIFI: u32 = 2;
pub const NM_DEVICE_MODEM: u32 = 8;
pub const NM_STATE_ACTIVATED: u32 = 100;
pub const NM_ACTIVE_STATE_ACTIVATED: u32 = 2;

pub const PSK_FLAG: u32 = 0x100;
pub const SAE_FLAG: u32 = 0x400;

pub fn personal_auth(flags: u32) -> Option<&'static str> {
    if flags & PSK_FLAG != 0 {
        Some("wpa-psk")
    } else if flags & SAE_FLAG != 0 {
        Some("sae")
    } else {
        None
    }
}

pub fn mobile_generation(bits: u32) -> &'static str {
    const GSM: u32 = 1 << 1;
    const GSM_COMPACT: u32 = 1 << 2;
    const GPRS: u32 = 1 << 3;
    const EDGE: u32 = 1 << 4;
    const UMTS_TO_HSPA_PLUS: u32 = 0b11111 << 5;
    const LTE: u32 = 1 << 14;
    const NR5G: u32 = 1 << 15;
    const LTE_CAT_M: u32 = 1 << 16;
    const LTE_NB_IOT: u32 = 1 << 17;
    if bits & NR5G != 0 {
        "5G"
    } else if bits & (LTE | LTE_CAT_M | LTE_NB_IOT) != 0 {
        "LTE"
    } else if bits & UMTS_TO_HSPA_PLUS != 0 {
        "3G"
    } else if bits & (GSM | GSM_COMPACT | GPRS | EDGE) != 0 {
        "2G"
    } else {
        "unknown"
    }
}

pub fn band_name(frequency: u32) -> &'static str {
    match frequency {
        1..=2999 => "2.4 GHz",
        3000..=5924 => "5 GHz",
        5925.. => "6 GHz",
        _ => "unknown",
    }
}

pub fn wifi_signal_icon(strength: u8) -> &'static str {
    match strength {
        80.. => "network-wireless-signal-excellent-symbolic",
        60..80 => "network-wireless-signal-good-symbolic",
        40..60 => "network-wireless-signal-ok-symbolic",
        20..40 => "network-wireless-signal-weak-symbolic",
        _ => "network-wireless-signal-none-symbolic",
    }
}

pub fn cellular_signal_icon(strength: u8) -> &'static str {
    match strength {
        80.. => "network-cellular-signal-excellent-symbolic",
        60..80 => "network-cellular-signal-good-symbolic",
        40..60 => "network-cellular-signal-ok-symbolic",
        20..40 => "network-cellular-signal-weak-symbolic",
        _ => "network-cellular-signal-none-symbolic",
    }
}

/// Replace control characters so a hostile or unusual SSID cannot forge UI
/// layout; everything remains plain text.
pub fn sanitize_label(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { '\u{fffd}' } else { c })
        .collect()
}

const DETAIL_MAX_CHARS: usize = 32;

fn is_format_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}'
    )
}

/// Single-line, control-free, bounded detail text for compact dashboard tiles.
fn compact_detail(text: &str) -> String {
    let spaced: String = text
        .chars()
        .map(|ch| {
            if ch.is_control() || is_format_control(ch) {
                ' '
            } else {
                ch
            }
        })
        .collect();
    let compact = spaced.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.chars().count() <= DETAIL_MAX_CHARS {
        compact
    } else {
        let mut truncated: String = compact.chars().take(DETAIL_MAX_CHARS - 1).collect();
        truncated.push('\u{2026}');
        truncated
    }
}

const MAX_TOKEN_FIELD: usize = 512;
const MAX_TOKEN_FIELDS: usize = 8;
const MAX_TOKEN_LEN: usize = 4096;

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if !bytes.len().is_multiple_of(2) || bytes.len() > MAX_TOKEN_FIELD * 2 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let high = (pair[0] as char).to_digit(16)?;
        let low = (pair[1] as char).to_digit(16)?;
        out.push(((high << 4) | low) as u8);
    }
    Some(out)
}

/// Encode non-secret command generation/identity fields into an opaque target.
pub fn encode_token(fields: &[&[u8]]) -> String {
    if fields.len() > MAX_TOKEN_FIELDS {
        return String::new();
    }
    let mut out = String::from("v1");
    for field in fields {
        if field.len() > MAX_TOKEN_FIELD {
            return String::new();
        }
        out.push('-');
        out.push_str(&hex_encode(field));
    }
    if out.len() > MAX_TOKEN_LEN {
        String::new()
    } else {
        out
    }
}

pub fn decode_token(token: &str) -> Option<Vec<Vec<u8>>> {
    if token.len() > MAX_TOKEN_LEN {
        return None;
    }
    let mut parts = token.split('-');
    if parts.next()? != "v1" {
        return None;
    }
    let mut fields = Vec::new();
    for part in parts {
        if fields.len() >= MAX_TOKEN_FIELDS {
            return None;
        }
        fields.push(hex_decode(part)?);
    }
    Some(fields)
}

fn bool_field(value: bool) -> &'static [u8] {
    if value { b"1" } else { b"0" }
}

fn encoded_command(verb: &str, fields: &[&[u8]]) -> Command {
    Command::new(Service::Network, verb, encode_token(fields))
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct NmDevice {
    pub path: String,
    pub kind: u32,
    pub state: u32,
    pub interface: String,
    pub udi: String,
}

impl NmDevice {
    pub fn activated(&self) -> bool {
        self.state == NM_STATE_ACTIVATED
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct WifiNetwork {
    pub path: String,
    pub ssid: String,
    pub ssid_bytes: Vec<u8>,
    pub strength: u8,
    pub frequency: u32,
    pub secure: bool,
    pub personal: Option<String>,
    pub connected: bool,
}

impl WifiNetwork {
    pub fn band(&self) -> &'static str {
        band_name(self.frequency)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct WifiConnected {
    pub ssid: String,
    pub strength: u8,
    pub frequency: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ProfileKind {
    #[default]
    Other,
    Wifi,
    Gsm,
    Cdma,
    Vpn,
    Wireguard,
}

impl ProfileKind {
    pub fn from_type(ty: &str) -> Self {
        match ty {
            "802-11-wireless" => Self::Wifi,
            "gsm" => Self::Gsm,
            "cdma" => Self::Cdma,
            "vpn" => Self::Vpn,
            "wireguard" => Self::Wireguard,
            _ => Self::Other,
        }
    }

    pub fn is_mobile(self) -> bool {
        matches!(self, Self::Gsm | Self::Cdma)
    }

    pub fn is_vpn(self) -> bool {
        matches!(self, Self::Vpn | Self::Wireguard)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct SavedProfile {
    pub path: String,
    pub id: String,
    pub uuid: String,
    pub kind: ProfileKind,
    pub ssid_bytes: Vec<u8>,
    pub has_security: bool,
}

impl SavedProfile {
    pub fn display_name(&self) -> String {
        let name = self.id.trim();
        if !name.is_empty() {
            sanitize_label(name)
        } else if !self.uuid.trim().is_empty() {
            sanitize_label(self.uuid.trim())
        } else {
            "Unnamed connection".to_string()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ActiveConnection {
    pub path: String,
    pub id: String,
    pub kind: String,
    pub state: u32,
    pub connection: String,
    pub uuid: String,
    pub vpn: bool,
    pub devices: Vec<String>,
}

impl ActiveConnection {
    pub fn is_activated(&self) -> bool {
        self.state == NM_ACTIVE_STATE_ACTIVATED
    }

    pub fn is_vpn(&self) -> bool {
        self.vpn || self.kind == "vpn" || self.kind == "wireguard"
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct NmState {
    pub available: bool,
    pub wireless_enabled: Option<bool>,
    pub wwan_enabled: Option<bool>,
    pub primary_type: String,
    pub devices: Vec<NmDevice>,
    pub wifi_device: Option<String>,
    pub wifi_connected: Option<WifiConnected>,
    pub wifi_networks: Vec<WifiNetwork>,
    pub saved_profiles: Vec<SavedProfile>,
    pub active_connections: Vec<ActiveConnection>,
}

impl NmState {
    pub fn active_vpn_names(&self) -> Vec<&str> {
        self.active_connections
            .iter()
            .filter(|c| c.is_activated() && c.is_vpn())
            .map(|c| c.id.as_str())
            .collect()
    }

    pub fn profile_active_path(&self, profile_path: &str) -> Option<&str> {
        self.active_connections
            .iter()
            .find(|c| c.is_activated() && c.connection == profile_path)
            .map(|c| c.path.as_str())
    }

    pub fn saved_profile(&self, path: &str) -> Option<&SavedProfile> {
        self.saved_profiles.iter().find(|p| p.path == path)
    }

    pub fn active_connection(&self, path: &str) -> Option<&ActiveConnection> {
        self.active_connections.iter().find(|c| c.path == path)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ModemInfo {
    pub path: String,
    pub signal: Option<u8>,
    pub access_tech: u32,
    pub carrier: String,
}

impl ModemInfo {
    pub fn tech(&self) -> &'static str {
        mobile_generation(self.access_tech)
    }

    pub fn carrier_display(&self) -> String {
        let trimmed = self.carrier.trim();
        if trimmed.is_empty() {
            "unknown".to_string()
        } else {
            sanitize_label(trimmed)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct MmState {
    pub available: bool,
    pub modem: Option<ModemInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct BtDevice {
    pub path: String,
    pub mac: String,
    pub name: String,
    pub connected: bool,
    pub paired: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct BtState {
    pub available: bool,
    pub adapter: Option<String>,
    pub powered: Option<bool>,
    pub devices: Vec<BtDevice>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApIdentity {
    pub ssid_bytes: Vec<u8>,
    pub secure: bool,
    pub personal: Option<String>,
}

impl WifiNetwork {
    pub fn identity(&self) -> ApIdentity {
        ApIdentity {
            ssid_bytes: self.ssid_bytes.clone(),
            secure: self.secure,
            personal: self.personal.clone(),
        }
    }
}

pub fn ap_identity_matches(expected: &ApIdentity, live: &WifiNetwork) -> bool {
    live.ssid_bytes == expected.ssid_bytes
        && live.secure == expected.secure
        && live.personal == expected.personal
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingWifi {
    pub ap_path: String,
    pub ssid: String,
    pub ssid_bytes: Vec<u8>,
    pub secure: bool,
    pub personal: Option<String>,
}

impl PendingWifi {
    pub fn identity(&self) -> ApIdentity {
        ApIdentity {
            ssid_bytes: self.ssid_bytes.clone(),
            secure: self.secure,
            personal: self.personal.clone(),
        }
    }
}

pub struct RenderInput<'a> {
    pub nm: &'a NmState,
    pub mm: &'a MmState,
    pub bt: &'a BtState,
    pub speed: &'a SpeedRates,
    pub pending_wifi: Option<&'a PendingWifi>,
    pub notices: &'a BTreeMap<&'static str, String>,
    pub nm_owner: Option<&'a str>,
    pub bt_owner: Option<&'a str>,
}

pub fn render_view(input: &RenderInput) -> View {
    let mut view = View::default();
    view.items.insert(
        "network".to_string(),
        vec![network_item(input.nm, input.mm)],
    );
    view.items
        .insert("bluetooth".to_string(), vec![bluetooth_item(input.bt)]);
    view.items
        .insert("speed".to_string(), vec![speed_item(input.speed)]);
    view.panels
        .insert("network".to_string(), network_panel(input));
    view.panels
        .insert("bluetooth".to_string(), bluetooth_panel(input));
    view.screens.clear();
    view.error = None;
    view
}

fn append_vpn(mut tooltip: String, nm: &NmState) -> String {
    for name in nm.active_vpn_names() {
        tooltip.push_str("\nVPN: ");
        tooltip.push_str(&sanitize_label(name));
    }
    tooltip
}

fn symbolic(name: &str) -> Option<Icon> {
    Some(Icon::Name(name.to_string()))
}

fn wifi_summary_detail(nm: &NmState) -> String {
    if !nm.available {
        return "Unavailable".to_string();
    }
    if nm.wireless_enabled == Some(false) {
        return "Off".to_string();
    }
    if let Some(connected) = &nm.wifi_connected {
        let ssid = compact_detail(&connected.ssid);
        if !ssid.is_empty() {
            return ssid;
        }
        return "Connected".to_string();
    }
    if let Some(network) = nm.wifi_networks.iter().find(|network| network.connected) {
        let ssid = compact_detail(&network.ssid);
        if !ssid.is_empty() {
            return ssid;
        }
        return "Connected".to_string();
    }
    "Not connected".to_string()
}

fn mobile_summary_detail(nm: &NmState, mm: &MmState) -> String {
    if !nm.available {
        return "Unavailable".to_string();
    }
    match nm.wwan_enabled {
        Some(false) => return "Off".to_string(),
        None => return "Unavailable".to_string(),
        Some(true) => {}
    }
    if let Some(profile) = nm
        .saved_profiles
        .iter()
        .find(|profile| profile.kind.is_mobile() && nm.profile_active_path(&profile.path).is_some())
    {
        let name = compact_detail(&profile.display_name());
        if !name.is_empty() {
            return name;
        }
    }
    if let Some(active) = nm.active_connections.iter().find(|connection| {
        connection.is_activated() && (connection.kind == "gsm" || connection.kind == "cdma")
    }) {
        let name = compact_detail(&active.id);
        if !name.is_empty() {
            return name;
        }
    }
    if mm.available
        && let Some(modem) = &mm.modem
    {
        let carrier = compact_detail(&modem.carrier);
        let tech = modem.tech();
        let mut parts = Vec::new();
        if !carrier.is_empty() && carrier != "unknown" {
            parts.push(carrier);
        }
        if tech != "unknown" {
            parts.push(tech.to_string());
        }
        let summary = compact_detail(&parts.join(" \u{b7} "));
        if !summary.is_empty() {
            return summary;
        }
    }
    "Not connected".to_string()
}

fn bluetooth_summary_detail(bt: &BtState) -> String {
    if !bt.available || bt.adapter.is_none() {
        return "Unavailable".to_string();
    }
    match bt.powered {
        Some(false) => "Off".to_string(),
        None => "Unavailable".to_string(),
        Some(true) => {
            let connected: Vec<&BtDevice> = bt
                .devices
                .iter()
                .filter(|device| device.connected)
                .collect();
            match connected.len() {
                0 => "Not connected".to_string(),
                1 => {
                    let device = connected[0];
                    let name = compact_detail(&device.name);
                    if !name.is_empty() {
                        name
                    } else {
                        let mac = compact_detail(&device.mac);
                        if !mac.is_empty() {
                            mac
                        } else {
                            "Connected".to_string()
                        }
                    }
                }
                count => format!("{count} connected"),
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NetworkKind {
    Wifi,
    Mobile,
    Wired,
}

fn selected_kind(nm: &NmState) -> Option<NetworkKind> {
    if !nm.available {
        return None;
    }
    match nm.primary_type.as_str() {
        "802-11-wireless" => return Some(NetworkKind::Wifi),
        "gsm" | "cdma" => return Some(NetworkKind::Mobile),
        "802-3-ethernet" => return Some(NetworkKind::Wired),
        _ => {}
    }
    let activated = |kind: u32| {
        nm.devices
            .iter()
            .any(|device| device.activated() && device.kind == kind)
    };
    if activated(NM_DEVICE_ETHERNET) {
        Some(NetworkKind::Wired)
    } else if activated(NM_DEVICE_WIFI) {
        Some(NetworkKind::Wifi)
    } else if activated(NM_DEVICE_MODEM) {
        Some(NetworkKind::Mobile)
    } else {
        None
    }
}

pub fn network_item(nm: &NmState, mm: &MmState) -> Item {
    let mut item = Item {
        id: "network".to_string(),
        left: Action::Panel("network".to_string()),
        right: Action::Panel("network".to_string()),
        ..Item::default()
    };
    if !nm.available {
        item.icon = Some(Icon::Name("network-offline-symbolic".to_string()));
        item.detail = "Unavailable".to_string();
        item.tooltip = "Network unavailable\nNetworkManager is not running".to_string();
        return item;
    }
    match selected_kind(nm) {
        Some(NetworkKind::Wifi) => {
            item.detail = wifi_summary_detail(nm);
            if let Some(connected) = &nm.wifi_connected {
                item.text = connected.strength.to_string();
                item.icon = Some(Icon::Name(wifi_signal_icon(connected.strength).to_string()));
                item.tooltip = append_vpn(
                    format!(
                        "Wi-Fi\nSSID: {}\nSignal: {}%\nBand: {}",
                        sanitize_label(&connected.ssid),
                        connected.strength,
                        band_name(connected.frequency)
                    ),
                    nm,
                );
            } else {
                item.icon = Some(Icon::Name(
                    "network-wireless-signal-none-symbolic".to_string(),
                ));
                item.tooltip = append_vpn("Wi-Fi\nNot connected".to_string(), nm);
            }
        }
        Some(NetworkKind::Mobile) => {
            item.detail = mobile_summary_detail(nm, mm);
            item.icon = Some(Icon::Name(
                cellular_signal_icon(
                    mm.modem
                        .as_ref()
                        .and_then(|modem| modem.signal)
                        .unwrap_or(0),
                )
                .to_string(),
            ));
            let tooltip = if !mm.available {
                "Mobile data\nModemManager unavailable".to_string()
            } else if let Some(modem) = &mm.modem {
                item.text = modem.signal.map(|s| s.to_string()).unwrap_or_default();
                let signal = modem
                    .signal
                    .map(|s| format!("{s}%"))
                    .unwrap_or_else(|| "unknown".to_string());
                format!(
                    "Mobile data\nCarrier: {}\nSignal: {}\nNetwork: {}",
                    modem.carrier_display(),
                    signal,
                    modem.tech()
                )
            } else {
                "Mobile data\nNo modem found".to_string()
            };
            item.tooltip = append_vpn(tooltip, nm);
        }
        Some(NetworkKind::Wired) => {
            let raw_interface = nm
                .devices
                .iter()
                .find(|device| device.activated() && device.kind == NM_DEVICE_ETHERNET)
                .map(|device| device.interface.trim())
                .filter(|interface| !interface.is_empty());
            let interface = raw_interface
                .map(sanitize_label)
                .unwrap_or_else(|| "unknown".to_string());
            item.text = "Wired".to_string();
            item.detail = raw_interface
                .map(compact_detail)
                .filter(|detail| !detail.is_empty())
                .unwrap_or_else(|| "Wired".to_string());
            item.icon = Some(Icon::Name("network-wired-symbolic".to_string()));
            item.tooltip = append_vpn(format!("Wired\nInterface: {interface}"), nm);
        }
        None => {
            item.detail = "Offline".to_string();
            item.icon = Some(Icon::Name("network-offline-symbolic".to_string()));
            item.tooltip = append_vpn("Offline\nNo network connection".to_string(), nm);
        }
    }
    item
}

pub fn bluetooth_item(bt: &BtState) -> Item {
    let mut item = Item {
        id: "bluetooth".to_string(),
        left: Action::Panel("bluetooth".to_string()),
        right: Action::Panel(QUICK_SETTINGS_PANEL.to_string()),
        ..Item::default()
    };
    item.detail = bluetooth_summary_detail(bt);
    if !bt.available {
        item.text = "?".to_string();
        item.icon = Some(Icon::Name("bluetooth-disabled-symbolic".to_string()));
        item.tooltip = "Bluetooth unavailable".to_string();
        return item;
    }
    if bt.adapter.is_none() {
        item.text = "?".to_string();
        item.icon = Some(Icon::Name("bluetooth-disabled-symbolic".to_string()));
        item.tooltip = "No Bluetooth adapter found".to_string();
        return item;
    }
    match bt.powered {
        Some(false) => {
            item.icon = Some(Icon::Name("bluetooth-disabled-symbolic".to_string()));
            item.tooltip = "Bluetooth off".to_string();
        }
        None => {
            item.text = "?".to_string();
            item.icon = Some(Icon::Name("bluetooth-disabled-symbolic".to_string()));
            item.tooltip = "Bluetooth state unknown".to_string();
        }
        Some(true) => {
            item.icon = Some(Icon::Name("bluetooth-active-symbolic".to_string()));
            let connected: Vec<&BtDevice> = bt.devices.iter().filter(|d| d.connected).collect();
            if connected.is_empty() {
                item.tooltip = "Bluetooth on\nNot connected".to_string();
            } else {
                item.text = connected.len().to_string();
                let mut tooltip = format!("Bluetooth · {} connected", connected.len());
                for device in connected {
                    tooltip.push('\n');
                    tooltip.push_str(&sanitize_label(&device.name));
                }
                item.tooltip = tooltip;
            }
        }
    }
    item
}

pub fn speed_item(rates: &SpeedRates) -> Item {
    let down: f64 = rates.interfaces.iter().map(|rate| rate.down).sum();
    let up: f64 = rates.interfaces.iter().map(|rate| rate.up).sum();
    let mut tooltip = String::from("Network speed");
    if rates.interfaces.is_empty() {
        tooltip.push_str("\nNo counted interface is active");
    } else {
        for rate in &rates.interfaces {
            tooltip.push('\n');
            tooltip.push_str(&sanitize_label(&rate.name));
            if rate.present {
                tooltip.push_str("  ");
                tooltip.push_str(&format_speed(rate.down, '▾'));
                tooltip.push_str("  ");
                tooltip.push_str(&format_speed(rate.up, '▴'));
            } else {
                tooltip.push_str("  missing");
            }
        }
    }
    Item {
        id: "speed".to_string(),
        text: format!("{}\n{}", format_speed(down, '▾'), format_speed(up, '▴')),
        tooltip,
        ..Item::default()
    }
}

fn button_item(
    id: impl Into<String>,
    text: impl Into<String>,
    command: Command,
    tooltip: impl Into<String>,
    icon_name: &str,
) -> Item {
    Item {
        id: id.into(),
        text: text.into(),
        tooltip: tooltip.into(),
        icon: symbolic(icon_name),
        left: Action::Send(command),
        ..Item::default()
    }
}

fn disabled_item(
    id: impl Into<String>,
    text: impl Into<String>,
    tooltip: impl Into<String>,
    icon_name: &str,
) -> Item {
    Item {
        id: id.into(),
        text: text.into(),
        tooltip: tooltip.into(),
        icon: symbolic(icon_name),
        left: Action::None,
        ..Item::default()
    }
}

struct RadioSpec {
    id: &'static str,
    text: &'static str,
    target: &'static str,
    icon_on: &'static str,
    icon_off: &'static str,
    icon_unknown: &'static str,
    icon_unavailable: &'static str,
    tooltip_on: &'static str,
    tooltip_off: &'static str,
    tooltip_unknown: &'static str,
    tooltip_unavailable: &'static str,
}

const WIFI_RADIO: RadioSpec = RadioSpec {
    id: "wifi-radio",
    text: "Wi-Fi",
    target: "wifi",
    icon_on: "network-wireless-symbolic",
    icon_off: "network-wireless-disabled-symbolic",
    icon_unknown: "network-wireless-disabled-symbolic",
    icon_unavailable: "network-wireless-offline-symbolic",
    tooltip_on: "Disable Wi-Fi",
    tooltip_off: "Enable Wi-Fi",
    tooltip_unknown: "Wi-Fi radio state is unknown",
    tooltip_unavailable: "NetworkManager is not running",
};

const MOBILE_RADIO: RadioSpec = RadioSpec {
    id: "mobile-radio",
    text: "Mobile data",
    target: "wwan",
    icon_on: "network-cellular-connected-symbolic",
    icon_off: "network-cellular-disabled-symbolic",
    icon_unknown: "network-cellular-disabled-symbolic",
    icon_unavailable: "network-cellular-offline-symbolic",
    tooltip_on: "Disable mobile data",
    tooltip_off: "Enable mobile data",
    tooltip_unknown: "The mobile radio state is unknown",
    tooltip_unavailable: "NetworkManager is not running",
};

fn radio_item(
    spec: &RadioSpec,
    owner: &str,
    available: bool,
    enabled: Option<bool>,
    detail: String,
) -> Item {
    let mut item = if !available {
        disabled_item(
            spec.id,
            spec.text,
            spec.tooltip_unavailable,
            spec.icon_unavailable,
        )
    } else {
        match enabled {
            Some(enabled) => button_item(
                spec.id,
                spec.text,
                encoded_command("set_radio", &[owner.as_bytes(), spec.target.as_bytes()])
                    .value(if enabled { 0 } else { 1 }),
                if enabled {
                    spec.tooltip_on
                } else {
                    spec.tooltip_off
                },
                if enabled { spec.icon_on } else { spec.icon_off },
            ),
            None => disabled_item(spec.id, spec.text, spec.tooltip_unknown, spec.icon_unknown),
        }
    };
    item.detail = detail;
    item.indicator = Some(if available {
        match enabled {
            Some(true) => Indicator::On,
            Some(false) => Indicator::Off,
            None => Indicator::Unknown,
        }
    } else {
        Indicator::Unknown
    });
    item
}

fn profile_activate_command(owner: &str, profile: &SavedProfile) -> Command {
    encoded_command(
        "profile_activate",
        &[
            owner.as_bytes(),
            profile.path.as_bytes(),
            profile.uuid.as_bytes(),
        ],
    )
}

fn profile_deactivate_command(
    owner: &str,
    nm: &NmState,
    profile: &SavedProfile,
    active_path: &str,
) -> Command {
    let active = nm.active_connection(active_path);
    let uuid = active
        .map(|connection| {
            if connection.uuid.is_empty() {
                profile.uuid.clone()
            } else {
                connection.uuid.clone()
            }
        })
        .unwrap_or_else(|| profile.uuid.clone());
    let connection = active
        .map(|connection| connection.connection.clone())
        .unwrap_or_else(|| profile.path.clone());
    encoded_command(
        "profile_deactivate",
        &[
            owner.as_bytes(),
            active_path.as_bytes(),
            uuid.as_bytes(),
            connection.as_bytes(),
        ],
    )
}

fn security_description(network: &WifiNetwork) -> &'static str {
    if !network.secure {
        "Open"
    } else {
        match network.personal.as_deref() {
            Some("sae") => "WPA3 (SAE)",
            Some("wpa-psk") => "WPA/WPA2 personal",
            _ => "Enterprise / other",
        }
    }
}

fn wifi_network_item(nm: &NmState, owner: &str, index: usize, network: &WifiNetwork) -> Item {
    let name = sanitize_label(&network.ssid);
    let prefix = if network.connected { "✓ " } else { "" };
    let mut item = Item {
        id: format!("wifi-network-{index}"),
        text: format!("{prefix}{name}  {}%", network.strength),
        icon: Some(Icon::Name(
            if network.secure {
                "network-wireless-encrypted-symbolic"
            } else {
                wifi_signal_icon(network.strength)
            }
            .to_string(),
        )),
        tooltip: format!(
            "Network: {}\nSignal: {}%\nBand: {}\nSecurity: {}",
            name,
            network.strength,
            network.band(),
            security_description(network)
        ),
        ..Item::default()
    };
    if network.connected {
        item.tooltip.push_str("\nClick to disconnect");
        let device = nm.wifi_device.clone().unwrap_or_default();
        let interface = nm
            .devices
            .iter()
            .find(|candidate| candidate.path == device)
            .map(|candidate| candidate.interface.as_str())
            .unwrap_or("");
        item.left = Action::Send(encoded_command(
            "wifi_disconnect",
            &[owner.as_bytes(), device.as_bytes(), interface.as_bytes()],
        ));
    } else if network.secure && network.personal.is_none() {
        item.tooltip
            .push_str("\nUse Wi-Fi Settings to connect to this network");
        item.left = Action::None;
    } else {
        item.tooltip.push_str("\nClick to connect");
        let personal = network.personal.as_deref().unwrap_or("");
        item.left = Action::Send(encoded_command(
            "wifi_join",
            &[
                owner.as_bytes(),
                network.path.as_bytes(),
                &network.ssid_bytes,
                bool_field(network.secure),
                personal.as_bytes(),
            ],
        ));
    }
    item
}

pub fn network_panel(input: &RenderInput<'_>) -> Panel {
    let nm = input.nm;
    let owner = input.nm_owner.unwrap_or("");
    // Summary details are already compact, control-free and bounded.
    let wifi_item = radio_item(
        &WIFI_RADIO,
        owner,
        nm.available,
        nm.wireless_enabled,
        wifi_summary_detail(nm),
    );
    let mobile_item = radio_item(
        &MOBILE_RADIO,
        owner,
        nm.available,
        nm.wwan_enabled,
        mobile_summary_detail(nm, input.mm),
    );

    let settings_row = Row::Buttons(vec![
        button_item(
            "wifi-settings",
            "Wi-Fi Settings…",
            Command::new(Service::Network, "open_settings", "wifi"),
            "Open network settings",
            "preferences-system-network-symbolic",
        ),
        button_item(
            "mobile-settings",
            "Mobile Settings…",
            Command::new(Service::Network, "open_settings", "mobile"),
            "Open mobile broadband settings",
            "preferences-system-network-symbolic",
        ),
    ]);
    let mut rows = vec![Row::Buttons(vec![wifi_item, mobile_item]), settings_row];
    if !nm.available {
        rows.push(Row::Text("NetworkManager unavailable".to_string()));
        return Panel {
            title: "Network".to_string(),
            radio: None,
            rows,
        };
    }
    if let Some(notice) = input.notices.get("wifi") {
        rows.push(Row::Text(notice.clone()));
    }
    if let Some(pending) = input.pending_wifi {
        let personal = pending.personal.as_deref().unwrap_or("");
        rows.push(Row::Password {
            label: format!("Password for {}", sanitize_label(&pending.ssid)),
            submit: encoded_command(
                "wifi_password",
                &[
                    owner.as_bytes(),
                    pending.ap_path.as_bytes(),
                    &pending.ssid_bytes,
                    bool_field(pending.secure),
                    personal.as_bytes(),
                ],
            ),
        });
        rows.push(Row::Buttons(vec![button_item(
            "wifi-password-cancel",
            "Cancel",
            Command::new(Service::Network, "cancel_password", ""),
            "Cancel joining this network",
            "window-close-symbolic",
        )]));
    }
    if let Some(notice) = input.notices.get("mobile") {
        rows.push(Row::Text(notice.clone()));
    }

    rows.push(Row::Heading("Mobile data".to_string()));
    match (&input.mm.available, &input.mm.modem) {
        (true, Some(modem)) => {
            let signal = modem
                .signal
                .map(|s| format!("{s}%"))
                .unwrap_or_else(|| "unknown signal".to_string());
            rows.push(Row::Text(format!(
                "{} · {} · {signal}",
                modem.carrier_display(),
                modem.tech()
            )));
        }
        (true, None) => rows.push(Row::Text("No modem found".to_string())),
        (false, _) => rows.push(Row::Text("ModemManager unavailable".to_string())),
    }
    if !nm
        .saved_profiles
        .iter()
        .any(|profile| profile.kind.is_mobile())
    {
        rows.push(Row::Text("No saved mobile profiles".to_string()));
    } else {
        for (index, profile) in nm
            .saved_profiles
            .iter()
            .filter(|profile| profile.kind.is_mobile())
            .enumerate()
        {
            let name = profile.display_name();
            let active = nm.profile_active_path(&profile.path);
            let item = if let Some(active_path) = active {
                button_item(
                    format!("mobile-profile-{index}"),
                    format!("{name} · Connected"),
                    profile_deactivate_command(owner, nm, profile, active_path),
                    format!("Mobile profile: {name}\nClick to disconnect"),
                    "network-cellular-connected-symbolic",
                )
            } else if nm.wwan_enabled == Some(true) {
                button_item(
                    format!("mobile-profile-{index}"),
                    name.clone(),
                    profile_activate_command(owner, profile),
                    format!("Mobile profile: {name}\nClick to connect"),
                    "network-cellular-symbolic",
                )
            } else {
                disabled_item(
                    format!("mobile-profile-{index}"),
                    name.clone(),
                    format!("Mobile profile: {name}\nEnable mobile data first"),
                    "network-cellular-disabled-symbolic",
                )
            };
            rows.push(Row::Buttons(vec![item]));
        }
    }

    rows.push(Row::Heading("Wi-Fi networks".to_string()));
    match nm.wireless_enabled {
        Some(false) => rows.push(Row::Text("Wi-Fi is turned off".to_string())),
        Some(true) => {
            if nm.wifi_networks.is_empty() {
                rows.push(Row::Text(if nm.wifi_device.is_some() {
                    "No Wi-Fi networks available".to_string()
                } else {
                    "No Wi-Fi device found".to_string()
                }));
            } else {
                for (index, network) in nm.wifi_networks.iter().enumerate() {
                    rows.push(Row::Buttons(vec![wifi_network_item(
                        nm, owner, index, network,
                    )]));
                }
            }
        }
        None => rows.push(Row::Text("Wi-Fi state unknown".to_string())),
    }

    if nm
        .saved_profiles
        .iter()
        .any(|profile| profile.kind.is_vpn())
    {
        rows.push(Row::Heading("VPN".to_string()));
        for (index, profile) in nm
            .saved_profiles
            .iter()
            .filter(|profile| profile.kind.is_vpn())
            .enumerate()
        {
            let name = profile.display_name();
            let active = nm.profile_active_path(&profile.path);
            let item = match active {
                Some(active_path) => button_item(
                    format!("wifi-vpn-{index}"),
                    format!("{name} · Connected"),
                    profile_deactivate_command(owner, nm, profile, active_path),
                    format!("VPN connection: {name}\nClick to disconnect"),
                    "network-vpn-symbolic",
                ),
                None => button_item(
                    format!("wifi-vpn-{index}"),
                    name.clone(),
                    profile_activate_command(owner, profile),
                    format!("VPN connection: {name}\nClick to connect"),
                    "network-vpn-disconnected-symbolic",
                ),
            };
            rows.push(Row::Buttons(vec![item]));
        }
    }

    Panel {
        title: "Network".to_string(),
        radio: None,
        rows,
    }
}

pub fn bluetooth_panel(input: &RenderInput<'_>) -> Panel {
    let bt = input.bt;
    let owner = input.bt_owner.unwrap_or("");
    let radio = if bt.available && bt.adapter.is_some() {
        bt.powered
    } else {
        None
    };
    let mut rows = Vec::new();
    let mut controls = Vec::new();
    match (bt.available && bt.adapter.is_some(), bt.powered) {
        (true, Some(enabled)) => controls.push(button_item(
            "bt-radio",
            if enabled {
                "Turn Bluetooth Off"
            } else {
                "Turn Bluetooth On"
            },
            encoded_command("set_radio", &[owner.as_bytes(), b"bluetooth"]).value(if enabled {
                0
            } else {
                1
            }),
            if enabled {
                "Disable Bluetooth"
            } else {
                "Enable Bluetooth"
            },
            if enabled {
                "bluetooth-active-symbolic"
            } else {
                "bluetooth-disabled-symbolic"
            },
        )),
        (true, None) => controls.push(disabled_item(
            "bt-radio",
            "Unavailable",
            "The Bluetooth adapter state is unknown",
            "bluetooth-disabled-symbolic",
        )),
        (false, _) => controls.push(disabled_item(
            "bt-radio",
            "Unavailable",
            "No usable Bluetooth adapter",
            "bluetooth-hardware-disabled-symbolic",
        )),
    }
    if let Some(radio_item) = controls.first_mut() {
        radio_item.detail = bluetooth_summary_detail(bt);
    }
    controls.push(button_item(
        "bt-pair",
        "Open Blueman",
        Command::new(Service::Network, "open_settings", "pair"),
        "Open Blueman to manage and pair Bluetooth devices",
        "bluetooth-symbolic",
    ));
    rows.push(Row::Buttons(controls));

    if !bt.available {
        rows.push(Row::Text("Bluetooth unavailable".to_string()));
        return Panel {
            title: "Bluetooth".to_string(),
            radio,
            rows,
        };
    }
    if bt.adapter.is_none() {
        rows.push(Row::Text("No Bluetooth adapter found".to_string()));
        return Panel {
            title: "Bluetooth".to_string(),
            radio,
            rows,
        };
    }
    if let Some(notice) = input.notices.get("bluetooth") {
        rows.push(Row::Text(notice.clone()));
    }
    if bt.devices.is_empty() {
        rows.push(Row::Text("No known devices".to_string()));
    } else {
        let powered = bt.powered == Some(true);
        let mut devices: Vec<&BtDevice> = bt.devices.iter().collect();
        devices.sort_by(|a, b| {
            (!a.connected, !a.paired)
                .cmp(&(!b.connected, !b.paired))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.mac.cmp(&b.mac))
        });
        for (index, device) in devices.into_iter().enumerate() {
            let name = sanitize_label(&device.name);
            let status = if device.connected {
                "Connected"
            } else if device.paired {
                "Paired"
            } else {
                "Not paired"
            };
            let mut tooltip = format!(
                "Bluetooth device: {name}\nAddress: {}\nStatus: {status}",
                device.mac
            );
            let icon_name = if !powered {
                "bluetooth-disabled-symbolic"
            } else if device.connected {
                "bluetooth-active-symbolic"
            } else if device.paired {
                "bluetooth-symbolic"
            } else {
                "bluetooth-disconnected-symbolic"
            };
            let mut item = Item {
                id: format!("bluetooth-device-{index}"),
                text: format!("{name} · {status}"),
                icon: symbolic(icon_name),
                tooltip: String::new(),
                ..Item::default()
            };
            if !powered {
                tooltip.push_str("\nTurn Bluetooth on first");
                item.left = Action::None;
            } else if device.connected {
                tooltip.push_str("\nClick to disconnect");
                item.left = Action::Send(encoded_command(
                    "bt_disconnect",
                    &[owner.as_bytes(), device.mac.as_bytes()],
                ));
            } else if device.paired {
                tooltip.push_str("\nClick to connect");
                item.left = Action::Send(encoded_command(
                    "bt_connect",
                    &[owner.as_bytes(), device.mac.as_bytes()],
                ));
            } else {
                tooltip.push_str("\nClick to pair with Blueman");
                item.left = Action::Send(Command::new(Service::Network, "open_settings", "pair"));
            }
            item.tooltip = tooltip;
            rows.push(Row::Buttons(vec![item]));
        }
    }
    Panel {
        title: "Bluetooth".to_string(),
        radio,
        rows,
    }
}

/// Sort known devices: connected first, then paired, then other known devices.
pub fn sort_bt_devices(devices: &mut [BtDevice]) {
    devices.sort_by(|a, b| {
        (!a.connected, !a.paired)
            .cmp(&(!b.connected, !b.paired))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.mac.cmp(&b.mac))
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::speed::InterfaceRate;

    fn base_input<'a>(
        nm: &'a NmState,
        mm: &'a MmState,
        bt: &'a BtState,
        speed: &'a SpeedRates,
    ) -> RenderInput<'a> {
        RenderInput {
            nm,
            mm,
            bt,
            speed,
            pending_wifi: None,
            notices: &EMPTY_NOTICES,
            nm_owner: Some(":1.10"),
            bt_owner: Some(":1.12"),
        }
    }

    fn decode_text(command: &Command) -> Vec<String> {
        decode_token(&command.target)
            .expect("encoded token")
            .into_iter()
            .map(|field| String::from_utf8(field).expect("utf8 field"))
            .collect()
    }

    static EMPTY_NOTICES: std::sync::LazyLock<BTreeMap<&'static str, String>> =
        std::sync::LazyLock::new(BTreeMap::new);

    fn sample_networks() -> Vec<WifiNetwork> {
        vec![
            WifiNetwork {
                path: "/org/freedesktop/NetworkManager/AccessPoint/1".into(),
                ssid: "Home".into(),
                ssid_bytes: b"Home".to_vec(),
                strength: 84,
                frequency: 5180,
                secure: true,
                personal: Some("wpa-psk".into()),
                connected: true,
            },
            WifiNetwork {
                path: "/org/freedesktop/NetworkManager/AccessPoint/2".into(),
                ssid: "Cafe".into(),
                ssid_bytes: b"Cafe".to_vec(),
                strength: 42,
                frequency: 2412,
                secure: false,
                personal: None,
                connected: false,
            },
            WifiNetwork {
                path: "/org/freedesktop/NetworkManager/AccessPoint/3".into(),
                ssid: "Corp".into(),
                ssid_bytes: b"Corp".to_vec(),
                strength: 61,
                frequency: 5745,
                secure: true,
                personal: None,
                connected: false,
            },
        ]
    }

    #[test]
    fn maps_modem_access_technologies() {
        assert_eq!(mobile_generation(1 << 14), "LTE");
        assert_eq!(mobile_generation((1 << 14) | (1 << 15)), "5G");
        assert_eq!(mobile_generation(1 << 9), "3G");
        assert_eq!(mobile_generation(1 << 4), "2G");
        assert_eq!(mobile_generation(0), "unknown");
    }

    #[test]
    fn maps_personal_auth_flags() {
        assert_eq!(personal_auth(0), None);
        assert_eq!(personal_auth(0x200), None);
        assert_eq!(personal_auth(0x400), Some("sae"));
        assert_eq!(personal_auth(0x500), Some("wpa-psk"));
    }

    #[test]
    fn maps_signal_icons_and_bands() {
        assert_eq!(
            wifi_signal_icon(100),
            "network-wireless-signal-excellent-symbolic"
        );
        assert_eq!(wifi_signal_icon(50), "network-wireless-signal-ok-symbolic");
        assert_eq!(wifi_signal_icon(0), "network-wireless-signal-none-symbolic");
        assert_eq!(
            cellular_signal_icon(70),
            "network-cellular-signal-good-symbolic"
        );
        assert_eq!(band_name(2412), "2.4 GHz");
        assert_eq!(band_name(5180), "5 GHz");
        assert_eq!(band_name(6115), "6 GHz");
        assert_eq!(band_name(0), "unknown");
    }

    #[test]
    fn wifi_status_tooltip_has_ssid_band_and_vpn() {
        let nm = NmState {
            available: true,
            primary_type: "802-11-wireless".into(),
            wifi_connected: Some(WifiConnected {
                ssid: "Home\nNet".into(),
                strength: 84,
                frequency: 5180,
            }),
            active_connections: vec![ActiveConnection {
                path: "/org/freedesktop/NetworkManager/ActiveConnection/2".into(),
                id: "Work VPN".into(),
                kind: "vpn".into(),
                state: NM_ACTIVE_STATE_ACTIVATED,
                connection: "/org/freedesktop/NetworkManager/Settings/9".into(),
                uuid: "uuid-test".into(),
                vpn: true,
                devices: vec![],
            }],
            ..NmState::default()
        };
        let item = network_item(&nm, &MmState::default());
        assert_eq!(item.id, "network");
        assert_eq!(item.text, "84");
        assert!(
            item.icon
                == Some(Icon::Name(
                    "network-wireless-signal-excellent-symbolic".into()
                ))
        );
        assert!(item.tooltip.contains("SSID: Home\u{fffd}Net"));
        assert!(item.tooltip.contains("Signal: 84%"));
        assert!(item.tooltip.contains("Band: 5 GHz"));
        assert!(item.tooltip.contains("VPN: Work VPN"));
        assert!(matches!(item.left, Action::Panel(ref p) if p == "network"));
        assert!(matches!(item.right, Action::Panel(ref p) if p == "network"));
        assert!(item.middle == Action::None);
    }

    #[test]
    fn vpn_primary_falls_back_to_underlying_device() {
        let nm = NmState {
            available: true,
            primary_type: "vpn".into(),
            devices: vec![NmDevice {
                path: "/org/freedesktop/NetworkManager/Devices/1".into(),
                kind: NM_DEVICE_ETHERNET,
                state: NM_STATE_ACTIVATED,
                interface: "enp0s3".into(),
                udi: String::new(),
            }],
            active_connections: vec![ActiveConnection {
                path: "/org/freedesktop/NetworkManager/ActiveConnection/3".into(),
                id: "Tunnel".into(),
                kind: "wireguard".into(),
                state: NM_ACTIVE_STATE_ACTIVATED,
                connection: "/org/freedesktop/NetworkManager/Settings/3".into(),
                uuid: "uuid-test".into(),
                vpn: true,
                devices: vec![],
            }],
            ..NmState::default()
        };
        let item = network_item(&nm, &MmState::default());
        assert_eq!(item.text, "Wired");
        assert!(item.icon == Some(Icon::Name("network-wired-symbolic".into())));
        assert!(item.tooltip.contains("Interface: enp0s3"));
        assert!(item.tooltip.contains("VPN: Tunnel"));
    }

    #[test]
    fn mobile_status_shows_signal_carrier_and_technology() {
        let nm = NmState {
            available: true,
            primary_type: "gsm".into(),
            ..NmState::default()
        };
        let mm = MmState {
            available: true,
            modem: Some(ModemInfo {
                path: "/org/freedesktop/ModemManager1/Modem/0".into(),
                signal: Some(67),
                access_tech: (1 << 14) | (1 << 15),
                carrier: "Example Mobile".into(),
            }),
        };
        let item = network_item(&nm, &mm);
        assert_eq!(item.text, "67");
        assert!(item.icon == Some(Icon::Name("network-cellular-signal-good-symbolic".into())));
        assert!(item.tooltip.contains("Carrier: Example Mobile"));
        assert!(item.tooltip.contains("Network: 5G"));
    }

    #[test]
    fn offline_and_unavailable_are_distinct() {
        let offline = network_item(
            &NmState {
                available: true,
                ..NmState::default()
            },
            &MmState::default(),
        );
        assert_eq!(offline.text, "");
        assert!(offline.icon == Some(Icon::Name("network-offline-symbolic".into())));
        assert!(offline.tooltip.contains("Offline"));
        assert!(!offline.tooltip.contains("NetworkManager is not running"));
        assert!(matches!(offline.left, Action::Panel(ref p) if p == "network"));
        assert!(matches!(offline.right, Action::Panel(ref p) if p == "network"));
        assert!(offline.middle == Action::None);

        let unavailable = network_item(&NmState::default(), &MmState::default());
        assert!(unavailable.icon == Some(Icon::Name("network-offline-symbolic".into())));
        assert!(
            unavailable
                .tooltip
                .contains("NetworkManager is not running")
        );
        assert!(matches!(unavailable.left, Action::Panel(ref p) if p == "network"));
        assert!(matches!(unavailable.right, Action::Panel(ref p) if p == "network"));
        assert!(unavailable.middle == Action::None);
    }

    #[test]
    fn bluetooth_item_counts_and_right_click_opens_quick_settings() {
        let bt = BtState {
            available: true,
            adapter: Some("/org/bluez/hci0".into()),
            powered: Some(true),
            devices: vec![
                BtDevice {
                    path: "/org/bluez/hci0/dev_01".into(),
                    mac: "00:11:22:33:44:55".into(),
                    name: "Headphones".into(),
                    connected: true,
                    paired: true,
                },
                BtDevice {
                    path: "/org/bluez/hci0/dev_02".into(),
                    mac: "66:77:88:99:AA:BB".into(),
                    name: "Mouse".into(),
                    connected: true,
                    paired: true,
                },
            ],
        };
        let item = bluetooth_item(&bt);
        assert_eq!(item.text, "2");
        assert!(item.icon == Some(Icon::Name("bluetooth-active-symbolic".into())));
        assert!(item.tooltip.contains("2 connected"));
        assert!(item.tooltip.contains("Headphones"));
        assert!(matches!(item.left, Action::Panel(ref p) if p == "bluetooth"));
        assert!(matches!(item.right, Action::Panel(ref p) if p == "main"));

        let off = BtState {
            powered: Some(false),
            ..bt
        };
        let item = bluetooth_item(&off);
        assert_eq!(item.text, "");
        assert!(item.icon == Some(Icon::Name("bluetooth-disabled-symbolic".into())));
        assert!(item.tooltip.contains("off"));
    }

    #[test]
    fn sorts_known_bluetooth_devices() {
        let mut devices = vec![
            BtDevice {
                path: "3".into(),
                mac: "03".into(),
                name: "Zed".into(),
                connected: false,
                paired: false,
            },
            BtDevice {
                path: "2".into(),
                mac: "02".into(),
                name: "Beta".into(),
                connected: false,
                paired: true,
            },
            BtDevice {
                path: "1".into(),
                mac: "01".into(),
                name: "Alpha".into(),
                connected: true,
                paired: true,
            },
            BtDevice {
                path: "4".into(),
                mac: "04".into(),
                name: "alpha phone".into(),
                connected: false,
                paired: false,
            },
        ];
        sort_bt_devices(&mut devices);
        let names: Vec<&str> = devices.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, vec!["Alpha", "Beta", "alpha phone", "Zed"]);
    }

    #[test]
    fn speed_item_has_two_lines_and_distinct_missing_tooltip() {
        let rates = SpeedRates {
            interfaces: vec![
                InterfaceRate {
                    name: "wlan0".into(),
                    down: 2048.0,
                    up: 1024.0,
                    present: true,
                },
                InterfaceRate {
                    name: "ppp0".into(),
                    down: 0.0,
                    up: 0.0,
                    present: false,
                },
            ],
        };
        let item = speed_item(&rates);
        assert_eq!(item.text, "2K▾\n1K▴");
        assert!(item.tooltip.contains("wlan0  2K▾  1K▴"));
        assert!(item.tooltip.contains("ppp0  missing"));
        assert!(item.left == Action::None);
    }

    #[test]
    fn network_panel_rows_radios_settings_and_actions() {
        let nm = NmState {
            available: true,
            wireless_enabled: Some(true),
            wwan_enabled: Some(true),
            wifi_device: Some("/org/freedesktop/NetworkManager/Devices/2".into()),
            wifi_networks: sample_networks(),
            saved_profiles: vec![SavedProfile {
                path: "/org/freedesktop/NetworkManager/Settings/7".into(),
                id: "Office VPN".into(),
                uuid: "u-7".into(),
                kind: ProfileKind::Vpn,
                ssid_bytes: vec![],
                has_security: false,
            }],
            active_connections: vec![ActiveConnection {
                path: "/org/freedesktop/NetworkManager/ActiveConnection/9".into(),
                id: "Office VPN".into(),
                kind: "vpn".into(),
                state: NM_ACTIVE_STATE_ACTIVATED,
                connection: "/org/freedesktop/NetworkManager/Settings/7".into(),
                uuid: "uuid-test".into(),
                vpn: true,
                devices: vec![],
            }],
            ..NmState::default()
        };
        let mm = MmState::default();
        let bt = BtState::default();
        let speed = SpeedRates::default();
        let panel = network_panel(&base_input(&nm, &mm, &bt, &speed));
        assert_eq!(panel.title, "Network");
        assert_eq!(panel.radio, None);
        let Row::Buttons(radios) = &panel.rows[0] else {
            panic!("expected radio controls");
        };
        assert_eq!(radios.len(), 2);
        assert_eq!(radios[0].id, "wifi-radio");
        assert_eq!(radios[0].text, "Wi-Fi");
        assert_eq!(radios[0].indicator, Some(Indicator::On));
        assert_eq!(radios[0].detail, "Home");
        assert_icon(&radios[0], "network-wireless-symbolic");
        assert_eq!(radios[0].tooltip, "Disable Wi-Fi");
        assert!(matches!(
            &radios[0].left,
            Action::Send(c) if c.verb == "set_radio"
                && c.value == 0
                && decode_text(c) == vec![":1.10", "wifi"]
        ));
        assert_eq!(radios[1].id, "mobile-radio");
        assert_eq!(radios[1].text, "Mobile data");
        assert_eq!(radios[1].indicator, Some(Indicator::On));
        assert_eq!(radios[1].detail, "Not connected");
        assert_icon(&radios[1], "network-cellular-connected-symbolic");
        assert_eq!(radios[1].tooltip, "Disable mobile data");
        assert!(matches!(
            &radios[1].left,
            Action::Send(c) if c.verb == "set_radio"
                && c.value == 0
                && decode_text(c) == vec![":1.10", "wwan"]
        ));
        let Row::Buttons(settings) = &panel.rows[1] else {
            panic!("expected settings row");
        };
        assert_eq!(settings.len(), 2);
        assert_eq!(settings[0].id, "wifi-settings");
        assert_eq!(settings[1].id, "mobile-settings");
        assert!(matches!(
            &settings[0].left,
            Action::Send(c) if c.verb == "open_settings" && c.target == "wifi"
        ));
        assert!(matches!(
            &settings[1].left,
            Action::Send(c) if c.verb == "open_settings" && c.target == "mobile"
        ));
        let network_rows: Vec<&Item> = panel
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Buttons(items) if items.len() == 1 => Some(&items[0]),
                _ => None,
            })
            .collect();
        // Connected network -> disconnect.
        let connected = network_rows
            .iter()
            .find(|i| i.text.contains("Home"))
            .unwrap();
        assert!(matches!(
            &connected.left,
            Action::Send(c) if c.verb == "wifi_disconnect"
                && decode_text(c)
                    == vec![
                        ":1.10",
                        "/org/freedesktop/NetworkManager/Devices/2",
                        "",
                    ]
        ));
        // Open network -> join.
        let open = network_rows
            .iter()
            .find(|i| i.text.contains("Cafe"))
            .unwrap();
        assert!(matches!(
            &open.left,
            Action::Send(c) if c.verb == "wifi_join"
                && decode_text(c)
                    == vec![
                        ":1.10",
                        "/org/freedesktop/NetworkManager/AccessPoint/2",
                        "Cafe",
                        "0",
                        "",
                    ]
        ));
        // Enterprise network cannot be joined with a PSK prompt.
        let enterprise = network_rows
            .iter()
            .find(|i| i.text.contains("Corp"))
            .unwrap();
        assert!(enterprise.left == Action::None);
        assert!(enterprise.tooltip.contains("Wi-Fi Settings"));
        // VPN entry disconnects the active connection.
        let vpn = network_rows
            .iter()
            .find(|i| i.text.contains("Office VPN"))
            .unwrap();
        assert!(matches!(
            &vpn.left,
            Action::Send(c) if c.verb == "profile_deactivate"
                && decode_text(c)
                    == vec![
                        ":1.10",
                        "/org/freedesktop/NetworkManager/ActiveConnection/9",
                        "uuid-test",
                        "/org/freedesktop/NetworkManager/Settings/7",
                    ]
        ));
    }

    #[test]
    fn network_panel_shows_password_prompt_without_secret() {
        let nm = NmState {
            available: true,
            wireless_enabled: Some(true),
            wifi_networks: sample_networks(),
            saved_profiles: vec![SavedProfile {
                path: "/org/freedesktop/NetworkManager/Settings/7".into(),
                id: "Office VPN".into(),
                uuid: "u-7".into(),
                kind: ProfileKind::Vpn,
                ssid_bytes: vec![],
                has_security: false,
            }],
            ..NmState::default()
        };
        let mm = MmState::default();
        let bt = BtState::default();
        let speed = SpeedRates::default();
        let pending = PendingWifi {
            ap_path: "/org/freedesktop/NetworkManager/AccessPoint/1".into(),
            ssid: "Home".into(),
            ssid_bytes: b"Home".to_vec(),
            secure: true,
            personal: Some("wpa-psk".into()),
        };
        let input = RenderInput {
            nm: &nm,
            mm: &mm,
            bt: &bt,
            speed: &speed,
            pending_wifi: Some(&pending),
            notices: &EMPTY_NOTICES,
            nm_owner: Some(":1.10"),
            bt_owner: Some(":1.12"),
        };
        let panel = network_panel(&input);
        assert_eq!(panel.title, "Network");
        assert_eq!(panel.radio, None);
        let password = panel
            .rows
            .iter()
            .find_map(|row| match row {
                Row::Password { label, submit } => Some((label, submit)),
                _ => None,
            })
            .expect("password row");
        assert_eq!(password.0, "Password for Home");
        assert_eq!(password.1.verb, "wifi_password");
        assert_eq!(
            decode_text(password.1),
            vec![
                ":1.10",
                "/org/freedesktop/NetworkManager/AccessPoint/1",
                "Home",
                "1",
                "wpa-psk",
            ]
        );
        assert!(password.1.input.is_empty());
        let cancel = item_by_id(&panel, "wifi-password-cancel");
        assert!(matches!(
            &cancel.left,
            Action::Send(c) if c.verb == "cancel_password" && c.target.is_empty()
        ));
        let password_index = panel
            .rows
            .iter()
            .position(|row| matches!(row, Row::Password { .. }))
            .unwrap();
        for heading in ["Mobile data", "Wi-Fi networks", "VPN"] {
            let index = panel
                .rows
                .iter()
                .position(|row| matches!(row, Row::Heading(text) if text == heading))
                .unwrap_or_else(|| panic!("missing heading {heading}"));
            assert!(password_index < index);
        }
    }

    #[test]
    fn mobile_notice_does_not_shift_password_row_identity() {
        let nm = NmState {
            available: true,
            wireless_enabled: Some(true),
            wifi_networks: sample_networks(),
            ..NmState::default()
        };
        let mm = MmState::default();
        let bt = BtState::default();
        let speed = SpeedRates::default();
        let pending = PendingWifi {
            ap_path: "/org/freedesktop/NetworkManager/AccessPoint/1".into(),
            ssid: "Home".into(),
            ssid_bytes: b"Home".to_vec(),
            secure: true,
            personal: Some("wpa-psk".into()),
        };
        let without_mobile = network_panel(&RenderInput {
            nm: &nm,
            mm: &mm,
            bt: &bt,
            speed: &speed,
            pending_wifi: Some(&pending),
            notices: &EMPTY_NOTICES,
            nm_owner: Some(":1.10"),
            bt_owner: Some(":1.12"),
        });
        let notices = BTreeMap::from([("mobile", "Mobile error".to_string())]);
        let with_mobile = network_panel(&RenderInput {
            nm: &nm,
            mm: &mm,
            bt: &bt,
            speed: &speed,
            pending_wifi: Some(&pending),
            notices: &notices,
            nm_owner: Some(":1.10"),
            bt_owner: Some(":1.12"),
        });
        let password_index = |panel: &Panel| {
            panel
                .rows
                .iter()
                .position(|row| matches!(row, Row::Password { .. }))
                .expect("password row")
        };
        let without_index = password_index(&without_mobile);
        let with_index = password_index(&with_mobile);
        assert_eq!(without_index, with_index);
        assert!(without_mobile.rows[without_index] == with_mobile.rows[with_index]);
        let cancel_index = with_mobile
            .rows
            .iter()
            .position(|row| {
                matches!(row, Row::Buttons(items) if items.iter().any(|item| item.id == "wifi-password-cancel"))
            })
            .expect("cancel row");
        let mobile_notice_index = with_mobile
            .rows
            .iter()
            .position(|row| matches!(row, Row::Text(text) if text == "Mobile error"))
            .expect("mobile notice row");
        let mobile_heading_index = with_mobile
            .rows
            .iter()
            .position(|row| matches!(row, Row::Heading(text) if text == "Mobile data"))
            .expect("mobile heading");
        assert!(with_index < cancel_index);
        assert!(cancel_index < mobile_notice_index);
        assert!(mobile_notice_index < mobile_heading_index);
        assert!(
            !without_mobile
                .rows
                .iter()
                .any(|row| matches!(row, Row::Text(text) if text == "Mobile error"))
        );
    }

    #[test]
    fn network_panel_reports_radio_off_unknown_and_unavailable() {
        let mm = MmState::default();
        let bt = BtState::default();
        let speed = SpeedRates::default();
        let off = NmState {
            available: true,
            wireless_enabled: Some(false),
            wwan_enabled: Some(false),
            ..NmState::default()
        };
        let panel = network_panel(&base_input(&off, &mm, &bt, &speed));
        assert_eq!(panel.title, "Network");
        assert_eq!(panel.radio, None);
        assert!(
            panel
                .rows
                .iter()
                .any(|row| matches!(row, Row::Text(t) if t.contains("turned off")))
        );
        let Row::Buttons(radios) = &panel.rows[0] else {
            panic!("expected radio controls");
        };
        assert_eq!(radios[0].id, "wifi-radio");
        assert_eq!(radios[0].text, "Wi-Fi");
        assert_eq!(radios[0].indicator, Some(Indicator::Off));
        assert_eq!(radios[0].tooltip, "Enable Wi-Fi");
        assert_icon(&radios[0], "network-wireless-disabled-symbolic");
        assert!(matches!(
            radios[0].left,
            Action::Send(ref c) if c.value == 1
        ));
        assert_eq!(radios[1].id, "mobile-radio");
        assert_eq!(radios[1].text, "Mobile data");
        assert_eq!(radios[1].indicator, Some(Indicator::Off));
        assert_eq!(radios[1].tooltip, "Enable mobile data");
        assert_icon(&radios[1], "network-cellular-disabled-symbolic");
        assert!(matches!(
            radios[1].left,
            Action::Send(ref c) if c.value == 1
        ));
        assert!(matches!(&panel.rows[1], Row::Buttons(items) if items.len() == 2));

        let unknown = NmState {
            available: true,
            ..NmState::default()
        };
        let panel = network_panel(&base_input(&unknown, &mm, &bt, &speed));
        let Row::Buttons(radios) = &panel.rows[0] else {
            panic!("expected radio controls");
        };
        for radio in radios {
            assert_eq!(radio.indicator, Some(Indicator::Unknown));
            assert!(radio.left == Action::None);
        }
        assert_eq!(radios[0].tooltip, "Wi-Fi radio state is unknown");
        assert_eq!(radios[1].tooltip, "The mobile radio state is unknown");
        assert!(
            panel
                .rows
                .iter()
                .any(|row| matches!(row, Row::Text(t) if t == "Wi-Fi state unknown"))
        );

        let unavailable = NmState::default();
        let panel = network_panel(&base_input(&unavailable, &mm, &bt, &speed));
        assert_eq!(panel.title, "Network");
        assert_eq!(panel.radio, None);
        assert!(matches!(&panel.rows[0], Row::Buttons(items) if items.len() == 2));
        assert!(matches!(&panel.rows[1], Row::Buttons(items) if items.len() == 2));
        assert!(
            panel
                .rows
                .iter()
                .any(|row| matches!(row, Row::Text(t) if t.contains("NetworkManager unavailable")))
        );
        let Row::Buttons(radios) = &panel.rows[0] else {
            panic!("expected radio controls");
        };
        assert_eq!(radios[0].indicator, Some(Indicator::Unknown));
        assert_eq!(radios[1].indicator, Some(Indicator::Unknown));
        assert!(radios[0].left == Action::None);
        assert!(radios[1].left == Action::None);
        assert_icon(&radios[0], "network-wireless-offline-symbolic");
        assert_icon(&radios[1], "network-cellular-offline-symbolic");
    }

    #[test]
    fn network_panel_lists_mobile_profiles_and_disables_when_radio_off() {
        let nm = NmState {
            available: true,
            wwan_enabled: Some(false),
            saved_profiles: vec![
                SavedProfile {
                    path: "/org/freedesktop/NetworkManager/Settings/10".into(),
                    id: "SIM: work".into(),
                    uuid: "u-10".into(),
                    kind: ProfileKind::Gsm,
                    ssid_bytes: vec![],
                    has_security: false,
                },
                SavedProfile {
                    path: "/org/freedesktop/NetworkManager/Settings/11".into(),
                    id: "Wi-Fi profile".into(),
                    uuid: "u-11".into(),
                    kind: ProfileKind::Wifi,
                    ssid_bytes: b"Home".to_vec(),
                    has_security: true,
                },
            ],
            ..NmState::default()
        };
        let mm = MmState::default();
        let bt = BtState::default();
        let speed = SpeedRates::default();
        let panel = network_panel(&base_input(&nm, &mm, &bt, &speed));
        assert_eq!(panel.title, "Network");
        assert_eq!(panel.radio, None);
        assert_eq!(
            item_by_id(&panel, "mobile-radio").indicator,
            Some(Indicator::Off)
        );
        let profile_items: Vec<&Item> = panel
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Buttons(items) if items.len() == 1 => Some(&items[0]),
                _ => None,
            })
            .collect();
        assert_eq!(profile_items.len(), 1);
        assert_eq!(profile_items[0].id, "mobile-profile-0");
        assert!(profile_items[0].text.contains("SIM: work"));
        assert!(profile_items[0].left == Action::None);

        let on = NmState {
            wwan_enabled: Some(true),
            ..nm
        };
        let panel = network_panel(&base_input(&on, &mm, &bt, &speed));
        let Row::Buttons(profile_row) = panel
            .rows
            .iter()
            .find(|row| matches!(row, Row::Buttons(items) if items.len() == 1))
            .unwrap()
        else {
            unreachable!()
        };
        assert_eq!(profile_row[0].id, "mobile-profile-0");
        assert!(matches!(
            &profile_row[0].left,
            Action::Send(c) if c.verb == "profile_activate"
                && decode_text(c)
                    == vec![
                        ":1.10",
                        "/org/freedesktop/NetworkManager/Settings/10",
                        "u-10",
                    ]
        ));
    }

    #[test]
    fn bluetooth_panel_orders_devices_and_respects_radio() {
        let bt = BtState {
            available: true,
            adapter: Some("/org/bluez/hci0".into()),
            powered: Some(true),
            devices: vec![
                BtDevice {
                    path: "/org/bluez/hci0/dev_01".into(),
                    mac: "00:11:22:33:44:55".into(),
                    name: "Keyboard".into(),
                    connected: false,
                    paired: true,
                },
                BtDevice {
                    path: "/org/bluez/hci0/dev_02".into(),
                    mac: "66:77:88:99:AA:BB".into(),
                    name: "Speaker".into(),
                    connected: false,
                    paired: false,
                },
                BtDevice {
                    path: "/org/bluez/hci0/dev_03".into(),
                    mac: "AA:BB:CC:DD:EE:FF".into(),
                    name: "Headset".into(),
                    connected: true,
                    paired: true,
                },
            ],
        };
        let nm = NmState::default();
        let mm = MmState::default();
        let speed = SpeedRates::default();
        let panel = bluetooth_panel(&base_input(&nm, &mm, &bt, &speed));
        assert_eq!(panel.title, "Bluetooth");
        assert_eq!(panel.radio, Some(true));
        let items: Vec<&Item> = panel
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Buttons(items) if items.len() == 1 => Some(&items[0]),
                _ => None,
            })
            .collect();
        assert_eq!(items.len(), 3);
        assert!(matches!(
            &items[0].left,
            Action::Send(c) if c.verb == "bt_disconnect"
                && decode_text(c) == vec![":1.12", "AA:BB:CC:DD:EE:FF"]
        ));
        assert!(matches!(
            &items[1].left,
            Action::Send(c) if c.verb == "bt_connect"
                && decode_text(c) == vec![":1.12", "00:11:22:33:44:55"]
        ));
        assert!(matches!(
            &items[2].left,
            Action::Send(c) if c.verb == "open_settings" && c.target == "pair"
        ));

        let off = BtState {
            powered: Some(false),
            ..bt
        };
        let panel = bluetooth_panel(&base_input(&nm, &mm, &off, &speed));
        assert_eq!(panel.radio, Some(false));
        let items: Vec<&Item> = panel
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Buttons(items) if items.len() == 1 => Some(&items[0]),
                _ => None,
            })
            .collect();
        assert!(items.iter().all(|item| item.left == Action::None));
    }

    #[test]
    fn renders_full_view_with_only_network_keys() {
        let nm = NmState::default();
        let mm = MmState::default();
        let bt = BtState::default();
        let speed = SpeedRates::default();
        let view = render_view(&base_input(&nm, &mm, &bt, &speed));
        let keys: Vec<&str> = view.items.keys().map(String::as_str).collect();
        assert_eq!(keys, vec!["bluetooth", "network", "speed"]);
        let panels: Vec<&str> = view.panels.keys().map(String::as_str).collect();
        assert_eq!(panels, vec!["bluetooth", "network"]);
        for (key, items) in &view.items {
            assert_eq!(items.len(), 1);
            assert_eq!(&items[0].id, key);
        }
        assert!(view.screens.is_empty());
        assert_eq!(view.error, None);
        // Combined network panel, no legacy Wi-Fi or mobile panels.
        assert!(!view.panels.contains_key("wifi"));
        assert!(!view.panels.contains_key("mobile"));
        assert_eq!(view.panels["network"].title, "Network");
        assert_eq!(view.panels["network"].radio, None);
        let bar_network = &view.items["network"][0];
        assert!(matches!(bar_network.left, Action::Panel(ref p) if p == "network"));
        assert!(matches!(bar_network.right, Action::Panel(ref p) if p == "network"));
        assert!(bar_network.middle == Action::None);
        let Row::Buttons(radios) = &view.panels["network"].rows[0] else {
            panic!("expected radio controls");
        };
        assert_eq!(radios.len(), 2);
        assert_eq!(radios[0].id, "wifi-radio");
        assert_eq!(radios[1].id, "mobile-radio");
        assert_eq!(radios[0].indicator, Some(Indicator::Unknown));
        assert_eq!(radios[1].indicator, Some(Indicator::Unknown));
        let Row::Buttons(settings) = &view.panels["network"].rows[1] else {
            panic!("expected settings controls");
        };
        assert_eq!(
            settings
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["wifi-settings", "mobile-settings"]
        );
        assert_eq!(view.panels["bluetooth"].title, "Bluetooth");
        assert_eq!(view.panels["bluetooth"].radio, None);
    }

    #[test]
    fn command_tokens_round_trip_and_reject_truncation() {
        let token = encode_token(&[b":1.42", b"/path", b"", b"Home"]);
        assert_eq!(
            decode_token(&token).unwrap(),
            vec![
                b":1.42".to_vec(),
                b"/path".to_vec(),
                Vec::new(),
                b"Home".to_vec()
            ]
        );
        assert!(decode_token("raw-path").is_none());
        assert!(decode_token(&token[..token.len() - 1]).is_none());
        assert!(decode_token("v1-zz").is_none());
        assert!(encode_token(&[b"x".as_slice(); MAX_TOKEN_FIELDS + 1]).is_empty());
    }
    fn open_blueman_buttons(panel: &crate::model::Panel) -> Vec<&Item> {
        panel
            .rows
            .iter()
            .flat_map(|row| match row {
                Row::Buttons(items) => items.iter().collect::<Vec<_>>(),
                _ => Vec::new(),
            })
            .filter(|item| item.text == "Open Blueman")
            .collect()
    }

    #[test]
    fn open_blueman_button_available_without_adapter_or_power() {
        let nm = NmState::default();
        let mm = MmState::default();
        let speed = SpeedRates::default();

        let assert_button = |panel: &crate::model::Panel| {
            let buttons = open_blueman_buttons(panel);
            assert_eq!(buttons.len(), 1, "exactly one Open Blueman button");
            let button = buttons[0];
            assert!(matches!(
                &button.left,
                Action::Send(c) if c.verb == "open_settings" && c.target == "pair"
            ));
            assert!(button.tooltip.contains("manage"));
            assert!(button.tooltip.contains("pair"));
        };

        // Service unavailable: controls are rendered before the early return.
        let unavailable = BtState::default();
        let panel = bluetooth_panel(&base_input(&nm, &mm, &unavailable, &speed));
        assert!(
            panel
                .rows
                .iter()
                .any(|row| matches!(row, Row::Text(text) if text == "Bluetooth unavailable"))
        );
        assert_button(&panel);

        // BlueZ available but no adapter.
        let no_adapter = BtState {
            available: true,
            adapter: None,
            powered: None,
            devices: Vec::new(),
        };
        let panel = bluetooth_panel(&base_input(&nm, &mm, &no_adapter, &speed));
        assert!(
            panel
                .rows
                .iter()
                .any(|row| matches!(row, Row::Text(text) if text == "No Bluetooth adapter found"))
        );
        assert_button(&panel);

        // Adapter present but powered off, with devices still listed.
        let off = BtState {
            available: true,
            adapter: Some("/org/bluez/hci0".into()),
            powered: Some(false),
            devices: vec![BtDevice {
                path: "/org/bluez/hci0/dev_01".into(),
                mac: "00:11:22:33:44:55".into(),
                name: "Keyboard".into(),
                connected: false,
                paired: false,
            }],
        };
        let panel = bluetooth_panel(&base_input(&nm, &mm, &off, &speed));
        assert_button(&panel);

        // Unpaired-device click behavior is unchanged; only the popup control
        // row carries the single Open Blueman button.
        let on = BtState {
            powered: Some(true),
            ..off
        };
        let panel = bluetooth_panel(&base_input(&nm, &mm, &on, &speed));
        assert_button(&panel);
        let device = panel
            .rows
            .iter()
            .find_map(|row| match row {
                Row::Buttons(items) if items.iter().any(|item| item.text.contains("Keyboard")) => {
                    Some(&items[0])
                }
                _ => None,
            })
            .expect("unpaired device row");
        assert!(device.text.contains("Not paired"));
        assert!(matches!(
            &device.left,
            Action::Send(c) if c.verb == "open_settings" && c.target == "pair"
        ));
        assert!(device.tooltip.contains("Click to pair with Blueman"));
    }

    fn panel_items(panel: &crate::model::Panel) -> Vec<&Item> {
        panel
            .rows
            .iter()
            .flat_map(|row| match row {
                Row::Buttons(items) => items.iter().collect::<Vec<_>>(),
                _ => Vec::new(),
            })
            .collect()
    }

    fn item_by_id<'a>(panel: &'a crate::model::Panel, id: &str) -> &'a Item {
        panel_items(panel)
            .into_iter()
            .find(|item| item.id == id)
            .unwrap_or_else(|| panic!("missing item {id}"))
    }

    fn icon_name(item: &Item) -> Option<&str> {
        match item.icon.as_ref() {
            Some(Icon::Name(name)) => Some(name.as_str()),
            _ => None,
        }
    }

    fn assert_icon(item: &Item, expected: &str) {
        assert_eq!(icon_name(item), Some(expected), "item {}", item.id);
    }

    fn mobile_profile(path: &str, id: &str, uuid: &str) -> SavedProfile {
        SavedProfile {
            path: path.into(),
            id: id.into(),
            uuid: uuid.into(),
            kind: ProfileKind::Gsm,
            ssid_bytes: vec![],
            has_security: false,
        }
    }

    fn active_mobile(path: &str, id: &str, profile_path: &str, uuid: &str) -> ActiveConnection {
        ActiveConnection {
            path: path.into(),
            id: id.into(),
            kind: "gsm".into(),
            state: NM_ACTIVE_STATE_ACTIVATED,
            connection: profile_path.into(),
            uuid: uuid.into(),
            vpn: false,
            devices: vec![],
        }
    }

    #[test]
    fn network_item_detail_prefers_active_wifi_and_is_compact_sanitized() {
        let wifi = NmState {
            available: true,
            wireless_enabled: Some(true),
            primary_type: "802-11-wireless".into(),
            wifi_connected: Some(WifiConnected {
                ssid: " Home\nNet ".into(),
                strength: 84,
                frequency: 5180,
            }),
            ..NmState::default()
        };
        let item = network_item(&wifi, &MmState::default());
        assert_eq!(item.detail, "Home Net");
        assert!(matches!(item.left, Action::Panel(ref p) if p == "network"));
        assert!(matches!(item.right, Action::Panel(ref p) if p == "network"));
        assert!(item.middle == Action::None);

        let long_ssid = "A".repeat(40);
        let long_wifi = NmState {
            wifi_connected: Some(WifiConnected {
                ssid: long_ssid,
                strength: 60,
                frequency: 2412,
            }),
            ..wifi
        };
        let item = network_item(&long_wifi, &MmState::default());
        assert_eq!(item.detail.chars().count(), DETAIL_MAX_CHARS);
        assert!(item.detail.ends_with('…'));

        let item = network_item(&NmState::default(), &MmState::default());
        assert_eq!(item.detail, "Unavailable");

        let offline = network_item(
            &NmState {
                available: true,
                ..NmState::default()
            },
            &MmState::default(),
        );
        assert_eq!(offline.detail, "Offline");

        let wifi_off = network_item(
            &NmState {
                available: true,
                wireless_enabled: Some(false),
                primary_type: "802-11-wireless".into(),
                ..NmState::default()
            },
            &MmState::default(),
        );
        assert_eq!(wifi_off.detail, "Off");

        let wired = network_item(
            &NmState {
                available: true,
                primary_type: "802-3-ethernet".into(),
                devices: vec![NmDevice {
                    path: "/org/freedesktop/NetworkManager/Devices/1".into(),
                    kind: NM_DEVICE_ETHERNET,
                    state: NM_STATE_ACTIVATED,
                    interface: " enp0s3\n".into(),
                    udi: String::new(),
                }],
                ..NmState::default()
            },
            &MmState::default(),
        );
        assert_eq!(wired.detail, "enp0s3");
    }

    #[test]
    fn bluetooth_item_detail_prefers_connected_name_count_or_state() {
        assert_eq!(bluetooth_item(&BtState::default()).detail, "Unavailable");
        let no_adapter = BtState {
            available: true,
            adapter: None,
            powered: None,
            devices: Vec::new(),
        };
        assert_eq!(bluetooth_item(&no_adapter).detail, "Unavailable");

        let adapter = Some("/org/bluez/hci0".to_string());
        let off = BtState {
            available: true,
            adapter: adapter.clone(),
            powered: Some(false),
            devices: Vec::new(),
        };
        assert_eq!(bluetooth_item(&off).detail, "Off");

        let unknown = BtState {
            powered: None,
            ..off.clone()
        };
        assert_eq!(bluetooth_item(&unknown).detail, "Unavailable");

        let on_idle = BtState {
            powered: Some(true),
            ..off.clone()
        };
        assert_eq!(bluetooth_item(&on_idle).detail, "Not connected");

        let one = BtState {
            powered: Some(true),
            devices: vec![BtDevice {
                path: "/org/bluez/hci0/dev_1".into(),
                mac: "00:11:22:33:44:55".into(),
                name: " Head\nphones ".into(),
                connected: true,
                paired: true,
            }],
            ..off.clone()
        };
        assert_eq!(bluetooth_item(&one).detail, "Head phones");

        let long = BtState {
            devices: vec![BtDevice {
                name: "B".repeat(40),
                ..one.devices[0].clone()
            }],
            ..one.clone()
        };
        let detail = bluetooth_item(&long).detail;
        assert_eq!(detail.chars().count(), DETAIL_MAX_CHARS);
        assert!(detail.ends_with('…'));

        let two = BtState {
            devices: vec![
                one.devices[0].clone(),
                BtDevice {
                    path: "/org/bluez/hci0/dev_2".into(),
                    mac: "66:77:88:99:AA:BB".into(),
                    name: "Mouse".into(),
                    connected: true,
                    paired: true,
                },
            ],
            ..one.clone()
        };
        assert_eq!(bluetooth_item(&two).detail, "2 connected");
    }

    #[test]
    fn network_panel_radio_items_carry_summary_details() {
        let nm = NmState::default();
        let mm = MmState::default();
        let bt = BtState::default();
        let speed = SpeedRates::default();
        let panel = network_panel(&base_input(&nm, &mm, &bt, &speed));
        let Row::Buttons(controls) = &panel.rows[0] else {
            panic!("expected controls");
        };
        assert_eq!(controls[0].id, "wifi-radio");
        assert_eq!(controls[0].text, "Wi-Fi");
        assert_eq!(controls[0].detail, "Unavailable");
        assert_eq!(controls[0].indicator, Some(Indicator::Unknown));
        assert_eq!(controls[1].id, "mobile-radio");
        assert_eq!(controls[1].detail, "Unavailable");
        assert_eq!(controls[1].text, "Mobile data");
        assert_eq!(controls[1].tooltip, "NetworkManager is not running");
        assert_eq!(controls[1].indicator, Some(Indicator::Unknown));
        assert!(controls[1].left == Action::None);
        assert_icon(&controls[1], "network-cellular-offline-symbolic");
        assert_eq!(panel.title, "Network");
        assert_eq!(panel.radio, None);
        assert!(
            panel
                .rows
                .iter()
                .any(|row| matches!(row, Row::Text(text) if text == "NetworkManager unavailable"))
        );

        let off = NmState {
            available: true,
            wwan_enabled: Some(false),
            ..NmState::default()
        };
        let panel = network_panel(&base_input(&off, &mm, &bt, &speed));
        assert_eq!(item_by_id(&panel, "mobile-radio").detail, "Off");
        assert_eq!(item_by_id(&panel, "mobile-radio").text, "Mobile data");
        assert_eq!(
            item_by_id(&panel, "mobile-radio").tooltip,
            "Enable mobile data"
        );
        assert_eq!(
            item_by_id(&panel, "mobile-radio").indicator,
            Some(Indicator::Off)
        );
        assert_icon(
            item_by_id(&panel, "mobile-radio"),
            "network-cellular-disabled-symbolic",
        );
        assert_icon(
            item_by_id(&panel, "mobile-settings"),
            "preferences-system-network-symbolic",
        );

        let profile_path = "/org/freedesktop/NetworkManager/Settings/10";
        let on = NmState {
            available: true,
            wwan_enabled: Some(true),
            saved_profiles: vec![mobile_profile(profile_path, "SIM: work", "u-10")],
            active_connections: vec![active_mobile(
                "/org/freedesktop/NetworkManager/ActiveConnection/5",
                "SIM: work",
                profile_path,
                "u-10",
            )],
            ..NmState::default()
        };
        let panel = network_panel(&base_input(&on, &mm, &bt, &speed));
        assert_eq!(item_by_id(&panel, "mobile-radio").detail, "SIM: work");
        assert_eq!(item_by_id(&panel, "mobile-radio").text, "Mobile data");
        assert_eq!(
            item_by_id(&panel, "mobile-radio").tooltip,
            "Disable mobile data"
        );
        assert_eq!(
            item_by_id(&panel, "mobile-radio").indicator,
            Some(Indicator::On)
        );
        assert_icon(
            item_by_id(&panel, "mobile-radio"),
            "network-cellular-connected-symbolic",
        );

        let unsaved_active = NmState {
            saved_profiles: vec![],
            active_connections: vec![active_mobile(
                "/org/freedesktop/NetworkManager/ActiveConnection/6",
                "LTE\nline",
                "/missing",
                "u-unsaved",
            )],
            ..on.clone()
        };
        let panel = network_panel(&base_input(&unsaved_active, &mm, &bt, &speed));
        assert_eq!(item_by_id(&panel, "mobile-radio").detail, "LTE line");

        let modem_mm = MmState {
            available: true,
            modem: Some(ModemInfo {
                path: "/org/freedesktop/ModemManager1/Modem/0".into(),
                signal: Some(67),
                access_tech: 1 << 14,
                carrier: "Example Mobile".into(),
            }),
        };
        let idle_on = NmState {
            saved_profiles: vec![],
            active_connections: vec![],
            ..on
        };
        let panel = network_panel(&base_input(&idle_on, &modem_mm, &bt, &speed));
        assert_eq!(
            item_by_id(&panel, "mobile-radio").detail,
            "Example Mobile · LTE"
        );

        let panel = network_panel(&base_input(&idle_on, &mm, &bt, &speed));
        assert_eq!(item_by_id(&panel, "mobile-radio").detail, "Not connected");
    }

    #[test]
    fn panel_action_rows_restore_symbolic_icons() {
        let nm = NmState {
            available: true,
            wireless_enabled: Some(true),
            wifi_device: Some("/org/freedesktop/NetworkManager/Devices/2".into()),
            wifi_networks: sample_networks(),
            saved_profiles: vec![
                SavedProfile {
                    path: "/org/freedesktop/NetworkManager/Settings/7".into(),
                    id: "Office VPN".into(),
                    uuid: "u-7".into(),
                    kind: ProfileKind::Vpn,
                    ssid_bytes: vec![],
                    has_security: false,
                },
                SavedProfile {
                    path: "/org/freedesktop/NetworkManager/Settings/8".into(),
                    id: "Home VPN".into(),
                    uuid: "u-8".into(),
                    kind: ProfileKind::Wireguard,
                    ssid_bytes: vec![],
                    has_security: false,
                },
            ],
            active_connections: vec![ActiveConnection {
                path: "/org/freedesktop/NetworkManager/ActiveConnection/9".into(),
                id: "Office VPN".into(),
                kind: "vpn".into(),
                state: NM_ACTIVE_STATE_ACTIVATED,
                connection: "/org/freedesktop/NetworkManager/Settings/7".into(),
                uuid: "u-7".into(),
                vpn: true,
                devices: vec![],
            }],
            ..NmState::default()
        };
        let mm = MmState::default();
        let bt = BtState::default();
        let speed = SpeedRates::default();
        let panel = network_panel(&base_input(&nm, &mm, &bt, &speed));
        assert_eq!(panel.title, "Network");
        assert_eq!(panel.radio, None);
        assert_eq!(
            item_by_id(&panel, "wifi-radio").indicator,
            Some(Indicator::On)
        );
        assert_eq!(item_by_id(&panel, "wifi-radio").detail, "Home");
        assert_icon(
            item_by_id(&panel, "wifi-radio"),
            "network-wireless-symbolic",
        );
        assert_icon(
            item_by_id(&panel, "wifi-settings"),
            "preferences-system-network-symbolic",
        );
        assert_icon(
            item_by_id(&panel, "wifi-network-0"),
            "network-wireless-encrypted-symbolic",
        );
        assert!(
            item_by_id(&panel, "wifi-network-0")
                .text
                .starts_with("✓ Home")
        );
        assert_icon(
            item_by_id(&panel, "wifi-network-1"),
            "network-wireless-signal-ok-symbolic",
        );
        assert_eq!(item_by_id(&panel, "wifi-network-1").text, "Cafe  42%");
        assert_icon(
            item_by_id(&panel, "wifi-network-2"),
            "network-wireless-encrypted-symbolic",
        );
        assert!(item_by_id(&panel, "wifi-network-2").left == Action::None);
        assert_icon(item_by_id(&panel, "wifi-vpn-0"), "network-vpn-symbolic");
        assert!(
            item_by_id(&panel, "wifi-vpn-0")
                .text
                .ends_with("· Connected")
        );
        assert_icon(
            item_by_id(&panel, "wifi-vpn-1"),
            "network-vpn-disconnected-symbolic",
        );

        let pending = PendingWifi {
            ap_path: "/org/freedesktop/NetworkManager/AccessPoint/1".into(),
            ssid: "Home".into(),
            ssid_bytes: b"Home".to_vec(),
            secure: true,
            personal: Some("wpa-psk".into()),
        };
        let input = RenderInput {
            nm: &nm,
            mm: &mm,
            bt: &bt,
            speed: &speed,
            pending_wifi: Some(&pending),
            notices: &EMPTY_NOTICES,
            nm_owner: Some(":1.10"),
            bt_owner: Some(":1.12"),
        };
        let password_panel = network_panel(&input);
        assert_icon(
            item_by_id(&password_panel, "wifi-password-cancel"),
            "window-close-symbolic",
        );

        let mobile_on = NmState {
            available: true,
            wwan_enabled: Some(true),
            saved_profiles: vec![
                mobile_profile(
                    "/org/freedesktop/NetworkManager/Settings/10",
                    "SIM one",
                    "u-10",
                ),
                mobile_profile(
                    "/org/freedesktop/NetworkManager/Settings/11",
                    "SIM two",
                    "u-11",
                ),
            ],
            active_connections: vec![active_mobile(
                "/org/freedesktop/NetworkManager/ActiveConnection/5",
                "SIM one",
                "/org/freedesktop/NetworkManager/Settings/10",
                "u-10",
            )],
            ..NmState::default()
        };
        let panel = network_panel(&base_input(&mobile_on, &mm, &bt, &speed));
        assert_eq!(
            item_by_id(&panel, "mobile-radio").indicator,
            Some(Indicator::On)
        );
        assert_icon(
            item_by_id(&panel, "mobile-radio"),
            "network-cellular-connected-symbolic",
        );
        assert_icon(
            item_by_id(&panel, "mobile-settings"),
            "preferences-system-network-symbolic",
        );
        assert_icon(
            item_by_id(&panel, "mobile-profile-0"),
            "network-cellular-connected-symbolic",
        );
        assert_eq!(
            item_by_id(&panel, "mobile-profile-0").text,
            "SIM one · Connected"
        );
        assert_icon(
            item_by_id(&panel, "mobile-profile-1"),
            "network-cellular-symbolic",
        );
        let mobile_off = NmState {
            wwan_enabled: Some(false),
            active_connections: vec![],
            ..mobile_on
        };
        let panel = network_panel(&base_input(&mobile_off, &mm, &bt, &speed));
        assert_icon(
            item_by_id(&panel, "mobile-profile-0"),
            "network-cellular-disabled-symbolic",
        );
        assert!(item_by_id(&panel, "mobile-profile-0").left == Action::None);

        let bt_on = BtState {
            available: true,
            adapter: Some("/org/bluez/hci0".into()),
            powered: Some(true),
            devices: vec![
                BtDevice {
                    path: "/org/bluez/hci0/dev_01".into(),
                    mac: "00:11:22:33:44:55".into(),
                    name: "Keyboard".into(),
                    connected: false,
                    paired: true,
                },
                BtDevice {
                    path: "/org/bluez/hci0/dev_02".into(),
                    mac: "66:77:88:99:AA:BB".into(),
                    name: "Speaker".into(),
                    connected: false,
                    paired: false,
                },
                BtDevice {
                    path: "/org/bluez/hci0/dev_03".into(),
                    mac: "AA:BB:CC:DD:EE:FF".into(),
                    name: "Headset".into(),
                    connected: true,
                    paired: true,
                },
            ],
        };
        let panel = bluetooth_panel(&base_input(&NmState::default(), &mm, &bt_on, &speed));
        assert_icon(item_by_id(&panel, "bt-radio"), "bluetooth-active-symbolic");
        assert_icon(item_by_id(&panel, "bt-pair"), "bluetooth-symbolic");
        assert_eq!(item_by_id(&panel, "bt-pair").text, "Open Blueman");
        // Devices sort connected, paired, unpaired.
        assert_icon(
            item_by_id(&panel, "bluetooth-device-0"),
            "bluetooth-active-symbolic",
        );
        assert_eq!(
            item_by_id(&panel, "bluetooth-device-0").text,
            "Headset · Connected"
        );
        assert_icon(
            item_by_id(&panel, "bluetooth-device-1"),
            "bluetooth-symbolic",
        );
        assert_eq!(
            item_by_id(&panel, "bluetooth-device-1").text,
            "Keyboard · Paired"
        );
        assert_icon(
            item_by_id(&panel, "bluetooth-device-2"),
            "bluetooth-disconnected-symbolic",
        );
        assert_eq!(
            item_by_id(&panel, "bluetooth-device-2").text,
            "Speaker · Not paired"
        );
        assert!(matches!(
            &item_by_id(&panel, "bluetooth-device-2").left,
            Action::Send(c) if c.verb == "open_settings" && c.target == "pair"
        ));

        let bt_off = BtState {
            powered: Some(false),
            ..bt_on.clone()
        };
        let panel = bluetooth_panel(&base_input(&NmState::default(), &mm, &bt_off, &speed));
        assert_icon(
            item_by_id(&panel, "bt-radio"),
            "bluetooth-disabled-symbolic",
        );
        assert_icon(item_by_id(&panel, "bt-pair"), "bluetooth-symbolic");
        assert_icon(
            item_by_id(&panel, "bluetooth-device-0"),
            "bluetooth-disabled-symbolic",
        );
        assert!(item_by_id(&panel, "bluetooth-device-0").left == Action::None);

        let unavailable = BtState::default();
        let panel = bluetooth_panel(&base_input(&NmState::default(), &mm, &unavailable, &speed));
        assert_icon(
            item_by_id(&panel, "bt-radio"),
            "bluetooth-hardware-disabled-symbolic",
        );
        assert_icon(item_by_id(&panel, "bt-pair"), "bluetooth-symbolic");
        assert_eq!(item_by_id(&panel, "bt-pair").text, "Open Blueman");
    }

    #[test]
    fn network_panel_groups_controls_notices_password_and_lists() {
        let nm = NmState {
            available: true,
            wireless_enabled: Some(true),
            wwan_enabled: Some(true),
            wifi_device: Some("/org/freedesktop/NetworkManager/Devices/2".into()),
            wifi_networks: sample_networks(),
            saved_profiles: vec![
                mobile_profile(
                    "/org/freedesktop/NetworkManager/Settings/10",
                    "SIM one",
                    "u-10",
                ),
                SavedProfile {
                    path: "/org/freedesktop/NetworkManager/Settings/7".into(),
                    id: "Office VPN".into(),
                    uuid: "u-7".into(),
                    kind: ProfileKind::Vpn,
                    ssid_bytes: vec![],
                    has_security: false,
                },
            ],
            ..NmState::default()
        };
        let mm = MmState {
            available: true,
            modem: Some(ModemInfo {
                path: "/org/freedesktop/ModemManager1/Modem/0".into(),
                signal: Some(67),
                access_tech: 1 << 14,
                carrier: "Example Mobile".into(),
            }),
        };
        let bt = BtState::default();
        let speed = SpeedRates::default();
        let notices: BTreeMap<&'static str, String> = BTreeMap::from([
            ("wifi", "Wi-Fi notice".to_string()),
            ("mobile", "Mobile notice".to_string()),
        ]);
        let pending = PendingWifi {
            ap_path: "/org/freedesktop/NetworkManager/AccessPoint/1".into(),
            ssid: "Home".into(),
            ssid_bytes: b"Home".to_vec(),
            secure: true,
            personal: Some("wpa-psk".into()),
        };
        let input = RenderInput {
            nm: &nm,
            mm: &mm,
            bt: &bt,
            speed: &speed,
            pending_wifi: Some(&pending),
            notices: &notices,
            nm_owner: Some(":1.10"),
            bt_owner: Some(":1.12"),
        };
        let panel = network_panel(&input);
        assert_eq!(panel.title, "Network");
        assert_eq!(panel.radio, None);
        let Row::Buttons(radios) = &panel.rows[0] else {
            panic!("expected radio controls");
        };
        assert_eq!(
            radios
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["wifi-radio", "mobile-radio"]
        );
        assert_eq!(radios[0].detail, "Home");
        assert_eq!(radios[0].indicator, Some(Indicator::On));
        assert_eq!(radios[1].detail, "Example Mobile · LTE");
        assert_eq!(radios[1].indicator, Some(Indicator::On));
        let Row::Buttons(settings) = &panel.rows[1] else {
            panic!("expected settings row");
        };
        assert_eq!(
            settings
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["wifi-settings", "mobile-settings"]
        );

        let text_index = |needle: &str| {
            panel
                .rows
                .iter()
                .position(|row| matches!(row, Row::Text(text) if text == needle))
                .unwrap_or_else(|| panic!("missing text {needle}"))
        };
        let heading_index = |needle: &str| {
            panel
                .rows
                .iter()
                .position(|row| matches!(row, Row::Heading(text) if text == needle))
                .unwrap_or_else(|| panic!("missing heading {needle}"))
        };
        let item_index = |id: &str| {
            panel
                .rows
                .iter()
                .position(|row| {
                    matches!(row, Row::Buttons(items) if items.iter().any(|item| item.id == id))
                })
                .unwrap_or_else(|| panic!("missing item {id}"))
        };
        let wifi_notice = text_index("Wi-Fi notice");
        let mobile_notice = text_index("Mobile notice");
        let password = panel
            .rows
            .iter()
            .position(|row| matches!(row, Row::Password { .. }))
            .expect("password row");
        let cancel = item_index("wifi-password-cancel");
        let mobile_heading = heading_index("Mobile data");
        let wifi_heading = heading_index("Wi-Fi networks");
        let vpn_heading = heading_index("VPN");
        match &panel.rows[password] {
            Row::Password { label, submit } => {
                assert_eq!(label, "Password for Home");
                assert_eq!(submit.verb, "wifi_password");
                assert_eq!(
                    decode_text(submit),
                    vec![
                        ":1.10",
                        "/org/freedesktop/NetworkManager/AccessPoint/1",
                        "Home",
                        "1",
                        "wpa-psk"
                    ]
                );
            }
            _ => panic!("expected password row"),
        }
        assert!(wifi_notice < password);
        assert!(password < cancel);
        assert!(cancel < mobile_notice);
        assert!(mobile_notice < mobile_heading);
        assert!(mobile_heading < wifi_heading);
        assert!(wifi_heading < vpn_heading);
        // Mobile details and SIM profiles stay together above Wi-Fi APs.
        let modem = text_index("Example Mobile · LTE · 67%");
        let mobile_profile = item_index("mobile-profile-0");
        assert!(mobile_heading < modem && modem < wifi_heading);
        assert!(mobile_heading < mobile_profile && mobile_profile < wifi_heading);
        let wifi_ap = item_index("wifi-network-0");
        assert!(wifi_heading < wifi_ap && wifi_ap < vpn_heading);
        let vpn = item_index("wifi-vpn-0");
        assert!(vpn_heading < vpn);
    }

    #[test]
    fn network_panel_radio_details_are_sanitized() {
        let nm = NmState {
            available: true,
            wireless_enabled: Some(true),
            wwan_enabled: Some(true),
            wifi_connected: Some(WifiConnected {
                ssid: " Home\u{202e}\nNet\u{0007} ".into(),
                strength: 80,
                frequency: 5180,
            }),
            ..NmState::default()
        };
        let mm = MmState {
            available: true,
            modem: Some(ModemInfo {
                path: "/org/freedesktop/ModemManager1/Modem/0".into(),
                signal: Some(60),
                access_tech: 1 << 14,
                carrier: "Bad\u{200b}\nCarrier".into(),
            }),
        };
        let bt = BtState::default();
        let speed = SpeedRates::default();
        let panel = network_panel(&base_input(&nm, &mm, &bt, &speed));
        let Row::Buttons(radios) = &panel.rows[0] else {
            panic!("expected radio controls");
        };
        for radio in radios {
            assert!(
                !radio
                    .detail
                    .chars()
                    .any(|ch| ch.is_control() || is_format_control(ch))
            );
            assert!(radio.detail.chars().count() <= DETAIL_MAX_CHARS);
        }
        assert_eq!(radios[0].detail, "Home Net");
        assert_eq!(radios[1].detail, "Bad Carrier · LTE");
    }
}
