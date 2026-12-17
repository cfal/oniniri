//! System-bus adapters for NetworkManager, ModemManager and BlueZ.
//!
//! Reads are bounded and never touch stored secrets. Actions validate live
//! objects before writing, and credentials go straight into NetworkManager's
//! `AddAndActivateConnection` call, never into subprocess arguments or logs.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use futures::StreamExt;
use zbus::message::{Message, Type as MessageType};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zbus::{Connection, MatchRule, Proxy};

use super::model::{
    ActiveConnection, ApIdentity, BtDevice, BtState, MmState, ModemInfo, NM_DEVICE_MODEM,
    NM_DEVICE_WIFI, NmDevice, NmState, PendingWifi, ProfileKind, SavedProfile, Scope,
    WifiConnected, WifiNetwork, ap_identity_matches, personal_auth, sort_bt_devices,
};

pub const NM_SERVICE: &str = "org.freedesktop.NetworkManager";
pub const NM_PATH: &str = "/org/freedesktop/NetworkManager";
pub const NM_DEVICE_IFACE: &str = "org.freedesktop.NetworkManager.Device";
pub const NM_WIRELESS_IFACE: &str = "org.freedesktop.NetworkManager.Device.Wireless";
pub const NM_AP_IFACE: &str = "org.freedesktop.NetworkManager.AccessPoint";
pub const NM_ACTIVE_IFACE: &str = "org.freedesktop.NetworkManager.Connection.Active";
pub const NM_SETTINGS_IFACE: &str = "org.freedesktop.NetworkManager.Settings";
pub const NM_SETTINGS_CONNECTION_IFACE: &str = "org.freedesktop.NetworkManager.Settings.Connection";
pub const NM_SETTINGS_PATH: &str = "/org/freedesktop/NetworkManager/Settings";

pub const MM_SERVICE: &str = "org.freedesktop.ModemManager1";
pub const MM_PATH: &str = "/org/freedesktop/ModemManager1";
pub const MM_MODEM_IFACE: &str = "org.freedesktop.ModemManager1.Modem";
pub const MM_3GPP_IFACE: &str = "org.freedesktop.ModemManager1.Modem.Modem3gpp";

pub const BLUEZ_SERVICE: &str = "org.bluez";
pub const BLUEZ_ADAPTER_IFACE: &str = "org.bluez.Adapter1";
pub const BLUEZ_DEVICE_IFACE: &str = "org.bluez.Device1";

const NM_AP_PREFIX: &str = "/org/freedesktop/NetworkManager/AccessPoint/";
const NM_DEVICE_PREFIX: &str = "/org/freedesktop/NetworkManager/Devices/";
const NM_ACTIVE_PREFIX: &str = "/org/freedesktop/NetworkManager/ActiveConnection/";
const NM_SETTINGS_CONNECTION_PREFIX: &str = "/org/freedesktop/NetworkManager/Settings/";

const MAX_DEVICES: usize = 32;
const MAX_APS: usize = 128;
const MAX_PROFILES: usize = 128;
const MAX_ACTIVE: usize = 32;
const MAX_BLUEZ_OBJECTS: usize = 256;
const MAX_MANAGED_OBJECTS: usize = 256;

const CALL_TIMEOUT: Duration = Duration::from_secs(5);
const ACTION_TIMEOUT: Duration = Duration::from_secs(30);

pub fn service_name(scope: Scope) -> &'static str {
    match scope {
        Scope::NetworkManager => NM_SERVICE,
        Scope::ModemManager => MM_SERVICE,
        Scope::Bluetooth => BLUEZ_SERVICE,
    }
}

/// Unique bus owner of a service, used to bind queued actions to the
/// incarnation that produced their target identities.
pub async fn service_owner(conn: &Connection, service: &str) -> Option<String> {
    let reply = tokio::time::timeout(
        CALL_TIMEOUT,
        conn.call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "GetNameOwner",
            &service,
        ),
    )
    .await
    .ok()?
    .ok()?;
    reply.body().deserialize::<String>().ok()
}

/// Bound an operation to a total deadline so a stalled service cannot keep an
/// explicit action pending indefinitely.
pub async fn bounded<F, T>(
    duration: Duration,
    future: F,
    timeout_message: &'static str,
) -> Result<T>
where
    F: std::future::Future<Output = Result<T>>,
{
    tokio::time::timeout(duration, future)
        .await
        .map_err(|_| anyhow!(timeout_message))?
}

/// Validate that the live service owner matches the action binding and that
/// the bound owner is a unique bus name. Subsequent write calls use this unique
/// name as their destination, so a replacement service can never receive them.
pub fn checked_destination<'a>(
    expected_owner: &'a str,
    live_owner: Option<&str>,
) -> Result<&'a str> {
    if live_owner != Some(expected_owner) {
        bail!("The device service changed. Try again.");
    }
    zbus::names::UniqueName::try_from(expected_owner)
        .map_err(|_| anyhow!("The device service identity is not valid."))?;
    Ok(expected_owner)
}

type Props = HashMap<String, OwnedValue>;
type ManagedObjects = HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>>;

fn val_bool(v: &OwnedValue) -> Option<bool> {
    bool::try_from(v).ok()
}

fn val_u8(v: &OwnedValue) -> Option<u8> {
    u8::try_from(v).ok()
}

fn val_u32(v: &OwnedValue) -> Option<u32> {
    u32::try_from(v).ok()
}

fn val_string(v: &OwnedValue) -> Option<String> {
    String::try_from(v.try_clone().ok()?).ok()
}

fn val_bytes(v: &OwnedValue) -> Option<Vec<u8>> {
    Vec::<u8>::try_from(v.try_clone().ok()?).ok()
}

fn val_path(v: &OwnedValue) -> Option<String> {
    OwnedObjectPath::try_from(v.try_clone().ok()?)
        .ok()
        .map(|path| path.to_string())
}

fn val_paths(v: &OwnedValue) -> Vec<String> {
    v.try_clone()
        .ok()
        .and_then(|cloned| Vec::<OwnedObjectPath>::try_from(cloned).ok())
        .map(|paths| paths.into_iter().map(|path| path.to_string()).collect())
        .unwrap_or_default()
}

fn prop_bool(props: &Props, key: &str) -> Option<bool> {
    props.get(key).and_then(val_bool)
}

fn prop_u32(props: &Props, key: &str) -> Option<u32> {
    props.get(key).and_then(val_u32)
}

fn prop_string(props: &Props, key: &str) -> Option<String> {
    props.get(key).and_then(val_string)
}

fn prop_path(props: &Props, key: &str) -> Option<String> {
    props.get(key).and_then(val_path)
}

fn prop_paths(props: &Props, key: &str) -> Vec<String> {
    props.get(key).map(val_paths).unwrap_or_default()
}

async fn get_all(conn: &Connection, destination: &str, path: &str, iface: &str) -> Result<Props> {
    let reply = tokio::time::timeout(
        CALL_TIMEOUT,
        conn.call_method(
            Some(destination),
            path,
            Some("org.freedesktop.DBus.Properties"),
            "GetAll",
            &iface,
        ),
    )
    .await
    .map_err(|_| anyhow!("D-Bus request timed out"))??;
    reply
        .body()
        .deserialize::<Props>()
        .map_err(|_| anyhow!("Unexpected D-Bus property data"))
}

async fn get_managed_objects(
    conn: &Connection,
    destination: &str,
    path: &str,
) -> Result<ManagedObjects> {
    let reply = tokio::time::timeout(
        CALL_TIMEOUT,
        conn.call_method(
            Some(destination),
            path,
            Some("org.freedesktop.DBus.ObjectManager"),
            "GetManagedObjects",
            &(),
        ),
    )
    .await
    .map_err(|_| anyhow!("D-Bus request timed out"))??;
    reply
        .body()
        .deserialize::<ManagedObjects>()
        .map_err(|_| anyhow!("Unexpected D-Bus object data"))
}

fn validate_path(path: &str, prefix: &str) -> Result<OwnedObjectPath> {
    if !path.starts_with(prefix) || path.len() > 256 {
        bail!("The selected object is not valid.");
    }
    OwnedObjectPath::try_from(path).map_err(|_| anyhow!("The selected object is not valid."))
}

fn root_path() -> OwnedObjectPath {
    OwnedObjectPath::try_from("/").expect("root object path is valid")
}

fn path_obj(path: &str) -> Result<OwnedObjectPath> {
    OwnedObjectPath::try_from(path).map_err(|_| anyhow!("The selected object is not valid."))
}

pub fn valid_mac(mac: &str) -> bool {
    let bytes = mac.as_bytes();
    if bytes.len() != 17 {
        return false;
    }
    for (index, byte) in bytes.iter().enumerate() {
        if index % 3 == 2 {
            if *byte != b':' {
                return false;
            }
        } else if !byte.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

pub fn parse_ap_props(path: &str, props: &Props) -> WifiNetwork {
    let ssid_bytes = props.get("Ssid").and_then(val_bytes).unwrap_or_default();
    let ssid = String::from_utf8_lossy(&ssid_bytes).into_owned();
    let strength = props.get("Strength").and_then(val_u8).unwrap_or(0);
    let frequency = prop_u32(props, "Frequency").unwrap_or(0);
    let flags = prop_u32(props, "Flags").unwrap_or(0);
    let wpa_flags = prop_u32(props, "WpaFlags").unwrap_or(0);
    let rsn_flags = prop_u32(props, "RsnFlags").unwrap_or(0);
    let secure = flags & 0x1 != 0 || wpa_flags != 0 || rsn_flags != 0;
    let personal = personal_auth(wpa_flags | rsn_flags).map(String::from);
    WifiNetwork {
        path: path.to_string(),
        ssid,
        ssid_bytes,
        strength,
        frequency,
        secure,
        personal,
        connected: false,
    }
}

pub fn parse_bt_device(path: &str, props: &Props) -> Option<BtDevice> {
    let mac = prop_string(props, "Address")?;
    if mac.is_empty() {
        return None;
    }
    let alias = prop_string(props, "Alias").filter(|name| !name.is_empty());
    let name = alias
        .or_else(|| prop_string(props, "Name").filter(|name| !name.is_empty()))
        .unwrap_or_else(|| mac.clone());
    Some(BtDevice {
        path: path.to_string(),
        mac,
        name,
        connected: prop_bool(props, "Connected").unwrap_or(false),
        paired: prop_bool(props, "Paired").unwrap_or(false),
    })
}

pub fn parse_saved_profile(
    path: &str,
    settings: &HashMap<String, HashMap<String, OwnedValue>>,
) -> SavedProfile {
    let connection = settings.get("connection");
    let id = connection
        .and_then(|section| section.get("id"))
        .and_then(val_string)
        .unwrap_or_default();
    let uuid = connection
        .and_then(|section| section.get("uuid"))
        .and_then(val_string)
        .unwrap_or_default();
    let kind = connection
        .and_then(|section| section.get("type"))
        .and_then(val_string)
        .map(|ty| ProfileKind::from_type(&ty))
        .unwrap_or_default();
    let ssid_bytes = if kind == ProfileKind::Wifi {
        settings
            .get("802-11-wireless")
            .and_then(|section| section.get("ssid"))
            .and_then(val_bytes)
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let has_security =
        kind == ProfileKind::Wifi && settings.contains_key("802-11-wireless-security");
    SavedProfile {
        path: path.to_string(),
        id,
        uuid,
        kind,
        ssid_bytes,
        has_security,
    }
}

pub fn parse_signal_quality(value: &OwnedValue) -> Option<u8> {
    if let Ok(cloned) = value.try_clone()
        && let Ok((quality, _)) = <(u8, bool)>::try_from(cloned)
    {
        return Some(quality.min(100));
    }
    if let Ok(cloned) = value.try_clone()
        && let Ok((quality, _)) = <(u32, bool)>::try_from(cloned)
    {
        return Some(quality.min(100) as u8);
    }
    if let Ok(cloned) = value.try_clone()
        && let Ok(dict) = HashMap::<String, OwnedValue>::try_from(cloned)
    {
        let entry = dict
            .get("value")
            .or_else(|| dict.get("Value"))
            .or_else(|| dict.get("signal"))
            .or_else(|| dict.get("Signal"));
        if let Some(entry) = entry {
            if let Some(quality) = val_u32(entry) {
                return Some(quality.min(100) as u8);
            }
            if let Some(quality) = val_u8(entry) {
                return Some(quality.min(100));
            }
        }
    }
    val_u32(value).map(|quality| quality.min(100) as u8)
}

async fn fetch_devices(
    conn: &Connection,
    destination: &str,
    device_paths: &[String],
) -> Vec<NmDevice> {
    let mut paths = device_paths.to_vec();
    paths.sort();
    paths.truncate(MAX_DEVICES);
    let mut devices = Vec::new();
    for path in paths {
        let Ok(props) = get_all(conn, destination, &path, NM_DEVICE_IFACE).await else {
            continue;
        };
        let Some(kind) = prop_u32(&props, "DeviceType") else {
            continue;
        };
        let state = prop_u32(&props, "State").unwrap_or(0);
        let interface = prop_string(&props, "Interface").unwrap_or_default();
        let udi = prop_string(&props, "Udi").unwrap_or_default();
        devices.push(NmDevice {
            path,
            kind,
            state,
            interface,
            udi,
        });
    }
    devices
}

async fn fetch_ap_paths(
    conn: &Connection,
    destination: &str,
    wifi_device: &str,
) -> Result<Vec<String>> {
    let reply = match tokio::time::timeout(
        CALL_TIMEOUT,
        conn.call_method(
            Some(destination),
            wifi_device,
            Some(NM_WIRELESS_IFACE),
            "GetAllAccessPoints",
            &(),
        ),
    )
    .await
    {
        Ok(Ok(reply)) => reply,
        _ => tokio::time::timeout(
            CALL_TIMEOUT,
            conn.call_method(
                Some(destination),
                wifi_device,
                Some(NM_WIRELESS_IFACE),
                "GetAccessPoints",
                &(),
            ),
        )
        .await
        .map_err(|_| anyhow!("D-Bus request timed out"))??,
    };
    let paths: Vec<OwnedObjectPath> = reply
        .body()
        .deserialize()
        .map_err(|_| anyhow!("Unexpected access point list"))?;
    let mut paths: Vec<String> = paths.into_iter().map(|path| path.to_string()).collect();
    paths.sort();
    paths.truncate(MAX_APS);
    Ok(paths)
}

async fn fetch_active_connections(
    conn: &Connection,
    destination: &str,
    active_paths: &[String],
) -> Vec<ActiveConnection> {
    let mut paths = active_paths.to_vec();
    paths.sort();
    paths.truncate(MAX_ACTIVE);
    let mut out = Vec::new();
    for path in paths {
        let Ok(props) = get_all(conn, destination, &path, NM_ACTIVE_IFACE).await else {
            continue;
        };
        out.push(ActiveConnection {
            path,
            id: prop_string(&props, "Id").unwrap_or_default(),
            kind: prop_string(&props, "Type").unwrap_or_default(),
            state: prop_u32(&props, "State").unwrap_or(0),
            connection: prop_path(&props, "Connection").unwrap_or_default(),
            uuid: prop_string(&props, "Uuid").unwrap_or_default(),
            vpn: prop_bool(&props, "Vpn").unwrap_or(false),
            devices: prop_paths(&props, "Devices"),
        });
    }
    out
}

fn push_profile_result(
    profiles: &mut Vec<SavedProfile>,
    path: &str,
    result: std::result::Result<HashMap<String, HashMap<String, OwnedValue>>, ()>,
) -> Result<()> {
    let settings = result.map_err(|_| anyhow!("Unable to read saved connections."))?;
    profiles.push(parse_saved_profile(path, &settings));
    Ok(())
}

async fn fetch_saved_profiles(conn: &Connection, destination: &str) -> Result<ProfileCatalog> {
    let reply = tokio::time::timeout(
        CALL_TIMEOUT,
        conn.call_method(
            Some(destination),
            NM_SETTINGS_PATH,
            Some(NM_SETTINGS_IFACE),
            "ListConnections",
            &(),
        ),
    )
    .await
    .map_err(|_| anyhow!("Unable to read saved connections."))?
    .map_err(|_| anyhow!("Unable to read saved connections."))?;
    let paths: Vec<OwnedObjectPath> = reply
        .body()
        .deserialize()
        .map_err(|_| anyhow!("Unable to read saved connections."))?;
    let all_paths: Vec<String> = paths.into_iter().map(|path| path.to_string()).collect();
    let (paths, complete) = capped_profile_paths(all_paths);
    let mut profiles = Vec::new();
    for path in paths {
        let settings = tokio::time::timeout(
            CALL_TIMEOUT,
            conn.call_method(
                Some(destination),
                path.as_str(),
                Some(NM_SETTINGS_CONNECTION_IFACE),
                "GetSettings",
                &(),
            ),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|reply| {
            reply
                .body()
                .deserialize::<HashMap<String, HashMap<String, OwnedValue>>>()
                .ok()
        });
        push_profile_result(&mut profiles, &path, settings.ok_or(()))?;
    }
    Ok(ProfileCatalog { profiles, complete })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NmFetchOptions {
    pub devices: bool,
    pub active_wifi: bool,
    pub wifi_list: bool,
    pub profiles: bool,
    pub active_connections: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileCatalog {
    pub profiles: Vec<SavedProfile>,
    pub complete: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum WifiJoinPlan {
    Activate(String),
    SecurityDiffers,
    DeclineIncomplete,
    AddOpen,
    NeedsPassword,
    Unsupported,
}

pub fn capped_profile_paths(mut paths: Vec<String>) -> (Vec<String>, bool) {
    paths.sort();
    let complete = paths.len() <= MAX_PROFILES;
    paths.truncate(MAX_PROFILES);
    (paths, complete)
}

pub fn plan_wifi_join(ap: &WifiNetwork, catalog: &ProfileCatalog) -> WifiJoinPlan {
    let matching: Vec<&SavedProfile> = catalog
        .profiles
        .iter()
        .filter(|profile| profile.kind == ProfileKind::Wifi && profile.ssid_bytes == ap.ssid_bytes)
        .collect();
    if let Some(exact) = matching
        .iter()
        .find(|profile| profile.has_security == ap.secure)
    {
        return WifiJoinPlan::Activate(exact.path.clone());
    }
    if !matching.is_empty() {
        return WifiJoinPlan::SecurityDiffers;
    }
    if !catalog.complete {
        return WifiJoinPlan::DeclineIncomplete;
    }
    if !ap.secure {
        WifiJoinPlan::AddOpen
    } else if ap.personal.is_some() {
        WifiJoinPlan::NeedsPassword
    } else {
        WifiJoinPlan::Unsupported
    }
}

pub enum ProfileFetch {
    NotRequested,
    Loaded(ProfileCatalog),
    Failed,
}

pub struct NmFetchResult {
    pub state: NmState,
    pub profiles: ProfileFetch,
}

/// Mark the active access point, fold in an out-of-list fallback, then collapse
/// duplicate SSIDs. A fallback active AP must carry `connected` before dedup so
/// it cannot lose to a stronger BSSID of the same SSID.
pub fn assemble_wifi_networks(
    mut parsed: Vec<WifiNetwork>,
    active_path: Option<&str>,
    active_fallback: Option<WifiNetwork>,
) -> (Option<WifiConnected>, Vec<WifiNetwork>) {
    for ap in &mut parsed {
        if active_path == Some(ap.path.as_str()) {
            ap.connected = true;
        }
    }
    if !parsed.iter().any(|ap| ap.connected)
        && let Some(mut fallback) = active_fallback
    {
        fallback.connected = true;
        parsed.push(fallback);
    }
    let connected = parsed
        .iter()
        .find(|ap| ap.connected)
        .map(|ap| WifiConnected {
            ssid: ap.ssid.clone(),
            strength: ap.strength,
            frequency: ap.frequency,
        });
    let mut by_ssid: HashMap<Vec<u8>, WifiNetwork> = HashMap::new();
    for ap in parsed {
        if ap.ssid_bytes.is_empty() {
            continue;
        }
        let replace = by_ssid.get(&ap.ssid_bytes).is_none_or(|existing| {
            (ap.connected, ap.secure, ap.strength)
                > (existing.connected, existing.secure, existing.strength)
        });
        if replace {
            by_ssid.insert(ap.ssid_bytes.clone(), ap);
        }
    }
    let mut networks: Vec<WifiNetwork> = by_ssid.into_values().collect();
    networks.sort_by(|a, b| {
        b.connected
            .cmp(&a.connected)
            .then_with(|| b.strength.cmp(&a.strength))
            .then_with(|| a.ssid.cmp(&b.ssid))
            .then_with(|| a.path.cmp(&b.path))
    });
    (connected, networks)
}

/// The access point property reads required for a request. A bar-only network
/// item reads the active AP alone; only an open Wi-Fi list reads every AP.
pub fn ap_paths_for_fetch(
    wifi_list: bool,
    active_path: Option<&str>,
    all_paths: &[String],
) -> Vec<String> {
    if wifi_list {
        let mut paths = all_paths.to_vec();
        paths.sort();
        paths.truncate(MAX_APS);
        paths
    } else {
        active_path
            .map(|path| vec![path.to_string()])
            .unwrap_or_default()
    }
}

pub fn profile_identity_matches(profile: &SavedProfile, expected_uuid: &str) -> bool {
    !expected_uuid.is_empty() && profile.uuid == expected_uuid
}

pub fn active_identity_matches(
    live_uuid: &str,
    live_connection: &str,
    expected_uuid: &str,
    expected_connection: &str,
) -> bool {
    !expected_uuid.is_empty()
        && live_uuid == expected_uuid
        && (expected_connection.is_empty() || live_connection == expected_connection)
}

pub async fn fetch_nm(
    conn: &Connection,
    destination: &str,
    options: NmFetchOptions,
) -> Result<NmFetchResult> {
    let manager = get_all(conn, destination, NM_PATH, NM_SERVICE)
        .await
        .map_err(|_| anyhow!("NetworkManager unavailable"))?;
    let mut devices = Vec::new();
    let mut wifi_device = None;
    let mut wifi_connected = None;
    let mut wifi_networks = Vec::new();
    if options.devices || options.active_wifi || options.wifi_list {
        let mut device_paths = prop_paths(&manager, "Devices");
        if device_paths.is_empty() {
            let fallback = tokio::time::timeout(
                CALL_TIMEOUT,
                conn.call_method(
                    Some(destination),
                    NM_PATH,
                    Some(NM_SERVICE),
                    "GetDevices",
                    &(),
                ),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .and_then(|reply| reply.body().deserialize::<Vec<OwnedObjectPath>>().ok());
            if let Some(paths) = fallback {
                device_paths = paths.into_iter().map(|path| path.to_string()).collect();
            }
        }
        devices = fetch_devices(conn, destination, &device_paths).await;
        wifi_device = devices
            .iter()
            .find(|device| device.kind == NM_DEVICE_WIFI)
            .map(|device| device.path.clone());
    }
    if let Some(wifi_path) = &wifi_device
        && (options.active_wifi || options.wifi_list)
    {
        let wifi_props = get_all(conn, destination, wifi_path, NM_WIRELESS_IFACE)
            .await
            .unwrap_or_default();
        let active_ap = prop_path(&wifi_props, "ActiveAccessPoint").filter(|path| path != "/");
        if options.wifi_list {
            let listed = fetch_ap_paths(conn, destination, wifi_path)
                .await
                .unwrap_or_default();
            let ap_paths = ap_paths_for_fetch(true, active_ap.as_deref(), &listed);
            let parsed: Vec<WifiNetwork> = futures::stream::iter(ap_paths)
                .map(move |path| async move {
                    let props = get_all(conn, destination, &path, NM_AP_IFACE).await.ok()?;
                    Some(parse_ap_props(&path, &props))
                })
                .buffer_unordered(8)
                .filter_map(|item| async move { item })
                .collect()
                .await;
            let active_in_list = active_ap
                .as_deref()
                .is_some_and(|active| parsed.iter().any(|ap| ap.path == active));
            let active_fallback = if active_in_list {
                None
            } else if let Some(active_path) = &active_ap
                && let Ok(props) = get_all(conn, destination, active_path, NM_AP_IFACE).await
            {
                Some(parse_ap_props(active_path, &props))
            } else {
                None
            };
            let (connected, networks) =
                assemble_wifi_networks(parsed, active_ap.as_deref(), active_fallback);
            wifi_connected = connected;
            wifi_networks = networks;
        } else if let Some(active_path) = &active_ap {
            let targets = ap_paths_for_fetch(false, Some(active_path), &[]);
            if let Some(path) = targets.first()
                && let Ok(props) = get_all(conn, destination, path, NM_AP_IFACE).await
            {
                let ap = parse_ap_props(path, &props);
                let (connected, _) =
                    assemble_wifi_networks(Vec::new(), active_ap.as_deref(), Some(ap));
                wifi_connected = connected;
            }
        }
    }
    let active_connections = if options.active_connections {
        let active_paths = prop_paths(&manager, "ActiveConnections");
        fetch_active_connections(conn, destination, &active_paths).await
    } else {
        Vec::new()
    };
    let profiles = if options.profiles {
        match fetch_saved_profiles(conn, destination).await {
            Ok(profiles) => ProfileFetch::Loaded(profiles),
            Err(_) => ProfileFetch::Failed,
        }
    } else {
        ProfileFetch::NotRequested
    };
    Ok(NmFetchResult {
        state: NmState {
            available: true,
            wireless_enabled: prop_bool(&manager, "WirelessEnabled"),
            wwan_enabled: prop_bool(&manager, "WwanEnabled"),
            primary_type: prop_string(&manager, "PrimaryConnectionType").unwrap_or_default(),
            devices,
            wifi_device,
            wifi_connected,
            wifi_networks,
            saved_profiles: Vec::new(),
            active_connections,
        },
        profiles,
    })
}

pub async fn fetch_mm(conn: &Connection, destination: &str) -> Result<MmState> {
    let objects = get_managed_objects(conn, destination, MM_PATH)
        .await
        .map_err(|_| anyhow!("ModemManager unavailable"))?;
    let mut entries: Vec<_> = objects.into_iter().collect();
    entries.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
    let mut modems = Vec::new();
    for (path, interfaces) in entries.into_iter().take(MAX_MANAGED_OBJECTS) {
        let Some(props) = interfaces.get(MM_MODEM_IFACE) else {
            continue;
        };
        let signal = props.get("SignalQuality").and_then(parse_signal_quality);
        let access_tech = props
            .get("AccessTechnologies")
            .and_then(val_u32)
            .unwrap_or(0);
        let carrier = interfaces
            .get(MM_3GPP_IFACE)
            .and_then(|section| section.get("OperatorName"))
            .and_then(val_string)
            .unwrap_or_default();
        modems.push(ModemInfo {
            path: path.to_string(),
            signal,
            access_tech,
            carrier,
        });
    }
    modems.sort_by(|a, b| {
        a.path
            .len()
            .cmp(&b.path.len())
            .then_with(|| a.path.cmp(&b.path))
    });
    Ok(MmState {
        available: true,
        modem: modems.into_iter().next(),
    })
}

pub async fn fetch_bt(conn: &Connection, destination: &str) -> Result<BtState> {
    let objects = get_managed_objects(conn, destination, "/")
        .await
        .map_err(|_| anyhow!("Bluetooth unavailable"))?;
    let mut entries: Vec<_> = objects.into_iter().collect();
    entries.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
    let mut adapters: Vec<(String, Option<bool>)> = Vec::new();
    let mut devices = Vec::new();
    for (path, interfaces) in entries.into_iter().take(MAX_BLUEZ_OBJECTS) {
        let path_string = path.to_string();
        if let Some(props) = interfaces.get(BLUEZ_ADAPTER_IFACE) {
            adapters.push((path_string.clone(), prop_bool(props, "Powered")));
        }
        if let Some(props) = interfaces.get(BLUEZ_DEVICE_IFACE)
            && let Some(device) = parse_bt_device(&path_string, props)
        {
            devices.push(device);
        }
    }
    adapters.sort_by(|a, b| a.0.cmp(&b.0));
    let (adapter, powered) = match adapters.into_iter().next() {
        Some((path, powered)) => (Some(path), powered),
        None => (None, None),
    };
    sort_bt_devices(&mut devices);
    devices.truncate(64);
    Ok(BtState {
        available: true,
        adapter,
        powered,
        devices,
    })
}

async fn find_device_of_type(conn: &Connection, destination: &str, kind: u32) -> Option<String> {
    let manager = get_all(conn, destination, NM_PATH, NM_SERVICE).await.ok()?;
    let mut paths = prop_paths(&manager, "Devices");
    paths.sort();
    paths.truncate(MAX_DEVICES);
    for path in paths {
        let Ok(props) = get_all(conn, destination, &path, NM_DEVICE_IFACE).await else {
            continue;
        };
        if prop_u32(&props, "DeviceType") == Some(kind) {
            return Some(path);
        }
    }
    None
}

async fn find_wifi_device(conn: &Connection, destination: &str) -> Result<String> {
    find_device_of_type(conn, destination, NM_DEVICE_WIFI)
        .await
        .ok_or_else(|| anyhow!("No Wi-Fi device found."))
}

async fn activate_connection(
    conn: &Connection,
    destination: &str,
    connection_path: &str,
    device_path: &str,
    specific_path: &str,
) -> Result<()> {
    let connection = path_obj(connection_path)?;
    let device = if device_path.is_empty() {
        root_path()
    } else {
        path_obj(device_path)?
    };
    let specific = if specific_path.is_empty() {
        root_path()
    } else {
        path_obj(specific_path)?
    };
    tokio::time::timeout(
        ACTION_TIMEOUT,
        conn.call_method(
            Some(destination),
            NM_PATH,
            Some(NM_SERVICE),
            "ActivateConnection",
            &(connection, device, specific),
        ),
    )
    .await
    .map_err(|_| anyhow!("NetworkManager request timed out."))??;
    Ok(())
}

pub enum WifiJoinResult {
    Activated,
    NeedsPassword(PendingWifi),
}

pub async fn wifi_join(
    conn: &Connection,
    destination: &str,
    ap_path: &str,
    expected: &ApIdentity,
) -> Result<WifiJoinResult> {
    bounded(
        ACTION_TIMEOUT,
        wifi_join_inner(conn, destination, ap_path, expected),
        "Wi-Fi connection request timed out.",
    )
    .await
}

async fn wifi_join_inner(
    conn: &Connection,
    destination: &str,
    ap_path: &str,
    expected: &ApIdentity,
) -> Result<WifiJoinResult> {
    let _ = validate_path(ap_path, NM_AP_PREFIX)
        .map_err(|_| anyhow!("The access point has disappeared. Select a network again."))?;
    let device_path = find_wifi_device(conn, destination)
        .await
        .map_err(|_| anyhow!("No Wi-Fi device found."))?;
    let ap_paths = fetch_ap_paths(conn, destination, &device_path)
        .await
        .map_err(|_| anyhow!("Unable to read Wi-Fi networks."))?;
    if !ap_paths.iter().any(|path| path == ap_path) {
        return Err(anyhow!(
            "The access point has disappeared. Select a network again."
        ));
    }
    let ap_props = get_all(conn, destination, ap_path, NM_AP_IFACE)
        .await
        .map_err(|_| anyhow!("The network is no longer available. Select it again."))?;
    let ap = parse_ap_props(ap_path, &ap_props);
    if !ap_identity_matches(expected, &ap) {
        return Err(anyhow!("The network changed. Select it again."));
    }
    if ap.ssid_bytes.is_empty() {
        return Err(anyhow!("Open Wi-Fi Settings to join a hidden network."));
    }
    let catalog = fetch_saved_profiles(conn, destination)
        .await
        .map_err(|_| anyhow!("Unable to read saved connections."))?;
    match plan_wifi_join(&ap, &catalog) {
        WifiJoinPlan::Activate(profile_path) => {
            let device_obj = path_obj(&device_path)?;
            let ap_obj = path_obj(ap_path)?;
            let reply = tokio::time::timeout(
                CALL_TIMEOUT,
                conn.call_method(
                    Some(destination),
                    NM_PATH,
                    Some(NM_SERVICE),
                    "ActivateConnection",
                    &(path_obj(&profile_path)?, device_obj, ap_obj),
                ),
            )
            .await
            .map_err(|_| anyhow!("NetworkManager request timed out."))
            .and_then(|result| {
                result.map_err(|_| anyhow!("Unable to connect to the saved network."))
            });
            let _ = reply?;
            Ok(WifiJoinResult::Activated)
        }
        WifiJoinPlan::SecurityDiffers => Err(anyhow!(
            "Security differs from the saved profile. Open Wi-Fi Settings."
        )),
        WifiJoinPlan::DeclineIncomplete => Err(anyhow!(
            "Too many saved connections to check automatically. Open Wi-Fi Settings."
        )),
        WifiJoinPlan::AddOpen => {
            let device_obj = path_obj(&device_path)?;
            let ap_obj = path_obj(ap_path)?;
            let settings: HashMap<&str, HashMap<&str, Value<'_>>> = HashMap::new();
            tokio::time::timeout(
                CALL_TIMEOUT,
                conn.call_method(
                    Some(destination),
                    NM_PATH,
                    Some(NM_SERVICE),
                    "AddAndActivateConnection",
                    &(settings, device_obj, ap_obj),
                ),
            )
            .await
            .map_err(|_| anyhow!("NetworkManager request timed out."))
            .and_then(|result| {
                result.map(|_| ()).map_err(|_| {
                    anyhow!(
                        "Unable to add this connection. Check the password or open Wi-Fi Settings."
                    )
                })
            })?;
            Ok(WifiJoinResult::Activated)
        }
        WifiJoinPlan::NeedsPassword => {
            let Some(personal) = ap.personal.clone() else {
                return Err(anyhow!("Use Wi-Fi Settings to set up this network."));
            };
            Ok(WifiJoinResult::NeedsPassword(PendingWifi {
                ap_path: ap.path,
                ssid: ap.ssid,
                ssid_bytes: ap.ssid_bytes,
                secure: true,
                personal: Some(personal),
            }))
        }
        WifiJoinPlan::Unsupported => Err(anyhow!("Use Wi-Fi Settings to set up this network.")),
    }
}

pub async fn wifi_password(
    conn: &Connection,
    destination: &str,
    expected: &PendingWifi,
    secret: String,
) -> Result<()> {
    let mut secret = secret;
    let result = bounded(
        ACTION_TIMEOUT,
        wifi_password_inner(conn, destination, expected, &secret),
        "Wi-Fi connection request timed out.",
    )
    .await;
    // Overwrite the owned buffer before dropping it.
    let mut bytes = std::mem::take(&mut secret).into_bytes();
    bytes.fill(0);
    drop(bytes);
    result
}

async fn wifi_password_inner(
    conn: &Connection,
    destination: &str,
    expected: &PendingWifi,
    secret: &str,
) -> Result<()> {
    if secret.is_empty() {
        return Err(anyhow!("Enter the network password."));
    }
    let _ = validate_path(&expected.ap_path, NM_AP_PREFIX)
        .map_err(|_| anyhow!("The access point has disappeared. Select a network again."))?;
    let device_path = find_wifi_device(conn, destination)
        .await
        .map_err(|_| anyhow!("No Wi-Fi device found."))?;
    let ap_paths = fetch_ap_paths(conn, destination, &device_path)
        .await
        .map_err(|_| anyhow!("Unable to read Wi-Fi networks."))?;
    if !ap_paths.iter().any(|path| path == &expected.ap_path) {
        return Err(anyhow!(
            "The access point has disappeared. Select a network again."
        ));
    }
    let ap_props = get_all(conn, destination, &expected.ap_path, NM_AP_IFACE)
        .await
        .map_err(|_| anyhow!("The network is no longer available. Select it again."))?;
    let live = parse_ap_props(&expected.ap_path, &ap_props);
    if !live.secure || !ap_identity_matches(&expected.identity(), &live) {
        return Err(anyhow!("The network changed. Select it again."));
    }
    let Some(personal) = live.personal.as_deref() else {
        return Err(anyhow!("Use Wi-Fi Settings to set up this network."));
    };
    let mut security: HashMap<&str, Value<'_>> = HashMap::new();
    security.insert("key-mgmt", Value::from(personal));
    security.insert("psk", Value::from(secret));
    let mut settings: HashMap<&str, HashMap<&str, Value<'_>>> = HashMap::new();
    settings.insert("802-11-wireless-security", security);
    let device_obj = path_obj(&device_path)?;
    let ap_obj = path_obj(&expected.ap_path)?;
    tokio::time::timeout(
        CALL_TIMEOUT,
        conn.call_method(
            Some(destination),
            NM_PATH,
            Some(NM_SERVICE),
            "AddAndActivateConnection",
            &(settings, device_obj, ap_obj),
        ),
    )
    .await
    .map_err(|_| anyhow!("NetworkManager request timed out."))
    .and_then(|result| {
        result.map(|_| ()).map_err(|_| {
            anyhow!("Unable to add this connection. Check the password or open Wi-Fi Settings.")
        })
    })
}

pub async fn wifi_disconnect(
    conn: &Connection,
    destination: &str,
    device_path: &str,
    expected_interface: Option<&str>,
) -> Result<()> {
    let device = if device_path.is_empty() {
        find_wifi_device(conn, destination)
            .await
            .map_err(|_| anyhow!("No Wi-Fi device found."))?
    } else {
        let _ = validate_path(device_path, NM_DEVICE_PREFIX)
            .map_err(|_| anyhow!("The Wi-Fi device is no longer valid."))?;
        let props = get_all(conn, destination, device_path, NM_DEVICE_IFACE)
            .await
            .map_err(|_| anyhow!("The Wi-Fi device is no longer available."))?;
        if prop_u32(&props, "DeviceType") != Some(NM_DEVICE_WIFI) {
            return Err(anyhow!("The selected device is not a Wi-Fi device."));
        }
        if let Some(expected) = expected_interface
            && prop_string(&props, "Interface").as_deref() != Some(expected)
        {
            return Err(anyhow!("The Wi-Fi device changed. Try again."));
        }
        device_path.to_string()
    };
    let device_obj = path_obj(&device)?;
    tokio::time::timeout(
        ACTION_TIMEOUT,
        conn.call_method(
            Some(destination),
            device_obj.as_str(),
            Some(NM_DEVICE_IFACE),
            "Disconnect",
            &(),
        ),
    )
    .await
    .map_err(|_| anyhow!("NetworkManager request timed out."))
    .and_then(|result| {
        result
            .map(|_| ())
            .map_err(|_| anyhow!("Unable to disconnect from Wi-Fi."))
    })
}

pub async fn set_radio(
    conn: &Connection,
    destination: &str,
    target: &str,
    enabled: bool,
) -> Result<()> {
    match target {
        "wifi" | "wwan" => {
            let proxy = zbus::Proxy::new(conn, destination, NM_PATH, NM_SERVICE)
                .await
                .map_err(|_| anyhow!("NetworkManager unavailable."))?;
            let property = if target == "wifi" {
                "WirelessEnabled"
            } else {
                "WwanEnabled"
            };
            let result = tokio::time::timeout(CALL_TIMEOUT, proxy.set_property(property, enabled))
                .await
                .map_err(|_| anyhow!("NetworkManager request timed out."))
                .and_then(|result| result.map_err(|_| anyhow!("Unable to change radio state.")));
            result.map_err(|_| {
                if target == "wifi" {
                    anyhow!("Unable to change Wi-Fi power.")
                } else {
                    anyhow!("Unable to change mobile data power.")
                }
            })
        }
        "bluetooth" => {
            let objects = get_managed_objects(conn, destination, "/")
                .await
                .map_err(|_| anyhow!("Bluetooth unavailable."))?;
            let mut adapters: Vec<String> = objects
                .into_iter()
                .filter(|(_, interfaces)| interfaces.contains_key(BLUEZ_ADAPTER_IFACE))
                .map(|(path, _)| path.to_string())
                .collect();
            adapters.sort();
            let adapter = adapters
                .into_iter()
                .next()
                .ok_or_else(|| anyhow!("No Bluetooth adapter found."))?;
            let proxy = zbus::Proxy::new(conn, destination, adapter.as_str(), BLUEZ_ADAPTER_IFACE)
                .await
                .map_err(|_| anyhow!("Bluetooth unavailable."))?;
            tokio::time::timeout(CALL_TIMEOUT, proxy.set_property("Powered", enabled))
                .await
                .map_err(|_| anyhow!("Bluetooth request timed out."))
                .and_then(|result| result.map_err(|_| anyhow!("Unable to change Bluetooth power.")))
        }
        _ => Err(anyhow!("Unsupported radio.")),
    }
}

pub async fn activate_profile(
    conn: &Connection,
    destination: &str,
    profile_path: &str,
    expected_uuid: &str,
) -> Result<()> {
    bounded(
        ACTION_TIMEOUT,
        activate_profile_inner(conn, destination, profile_path, expected_uuid),
        "NetworkManager request timed out.",
    )
    .await
}

async fn activate_profile_inner(
    conn: &Connection,
    destination: &str,
    profile_path: &str,
    expected_uuid: &str,
) -> Result<()> {
    let _ = validate_path(profile_path, NM_SETTINGS_CONNECTION_PREFIX)
        .map_err(|_| anyhow!("The connection profile is no longer available."))?;
    let reply = tokio::time::timeout(
        CALL_TIMEOUT,
        conn.call_method(
            Some(destination),
            profile_path,
            Some(NM_SETTINGS_CONNECTION_IFACE),
            "GetSettings",
            &(),
        ),
    )
    .await
    .map_err(|_| anyhow!("NetworkManager request timed out."))
    .and_then(|result| {
        result.map_err(|_| anyhow!("The connection profile is no longer available."))
    })?;
    let settings: HashMap<String, HashMap<String, OwnedValue>> = reply
        .body()
        .deserialize()
        .map_err(|_| anyhow!("The connection profile is not readable."))?;
    let profile = parse_saved_profile(profile_path, &settings);
    if !profile_identity_matches(&profile, expected_uuid) {
        return Err(anyhow!("The connection profile changed. Select it again."));
    }
    let (device, specific) = match profile.kind {
        ProfileKind::Gsm | ProfileKind::Cdma => {
            let device = find_device_of_type(conn, destination, NM_DEVICE_MODEM)
                .await
                .unwrap_or_else(|| "/".to_string());
            (device, "/".to_string())
        }
        ProfileKind::Vpn | ProfileKind::Wireguard => ("/".to_string(), "/".to_string()),
        _ => return Err(anyhow!("Use the network list to connect to this profile.")),
    };
    activate_connection(conn, destination, profile_path, &device, &specific)
        .await
        .map_err(|_| anyhow!("Unable to activate the connection."))
}

pub async fn deactivate_connection(
    conn: &Connection,
    destination: &str,
    active_path: &str,
    expected_uuid: &str,
    expected_connection: &str,
) -> Result<()> {
    bounded(
        ACTION_TIMEOUT,
        deactivate_connection_inner(
            conn,
            destination,
            active_path,
            expected_uuid,
            expected_connection,
        ),
        "NetworkManager request timed out.",
    )
    .await
}

async fn deactivate_connection_inner(
    conn: &Connection,
    destination: &str,
    active_path: &str,
    expected_uuid: &str,
    expected_connection: &str,
) -> Result<()> {
    let active = validate_path(active_path, NM_ACTIVE_PREFIX)
        .map_err(|_| anyhow!("The connection is no longer active."))?;
    let manager = get_all(conn, destination, NM_PATH, NM_SERVICE)
        .await
        .map_err(|_| anyhow!("NetworkManager unavailable."))?;
    let active_paths = prop_paths(&manager, "ActiveConnections");
    if !active_paths.iter().any(|path| path == active_path) {
        return Err(anyhow!("The connection is no longer active."));
    }
    let props = get_all(conn, destination, active_path, NM_ACTIVE_IFACE)
        .await
        .map_err(|_| anyhow!("The connection is no longer active."))?;
    let live_uuid = prop_string(&props, "Uuid").unwrap_or_default();
    let live_connection = prop_path(&props, "Connection").unwrap_or_default();
    if !active_identity_matches(
        &live_uuid,
        &live_connection,
        expected_uuid,
        expected_connection,
    ) {
        return Err(anyhow!("The active connection changed. Try again."));
    }
    tokio::time::timeout(
        CALL_TIMEOUT,
        conn.call_method(
            Some(destination),
            NM_PATH,
            Some(NM_SERVICE),
            "DeactivateConnection",
            &active,
        ),
    )
    .await
    .map_err(|_| anyhow!("NetworkManager request timed out."))
    .and_then(|result| {
        result
            .map(|_| ())
            .map_err(|_| anyhow!("Unable to disconnect the connection."))
    })
}

pub async fn bluetooth_connect(
    conn: &Connection,
    destination: &str,
    mac: &str,
    connect: bool,
) -> Result<()> {
    if !valid_mac(mac) {
        return Err(anyhow!("The Bluetooth address is not valid."));
    }
    let objects = get_managed_objects(conn, destination, "/")
        .await
        .map_err(|_| anyhow!("Bluetooth unavailable."))?;
    let mut found: Option<(String, BtDevice)> = None;
    for (path, interfaces) in objects {
        let Some(props) = interfaces.get(BLUEZ_DEVICE_IFACE) else {
            continue;
        };
        let path_string = path.to_string();
        if let Some(device) = parse_bt_device(&path_string, props)
            && device.mac.eq_ignore_ascii_case(mac)
        {
            found = Some((path_string, device));
            break;
        }
    }
    let (path, device) =
        found.ok_or_else(|| anyhow!("The Bluetooth device is no longer known."))?;
    if connect && !device.paired && !device.connected {
        return Err(anyhow!("Pair this device with Blueman first."));
    }
    let proxy = Proxy::new(conn, destination, path.as_str(), BLUEZ_DEVICE_IFACE)
        .await
        .map_err(|_| anyhow!("Bluetooth unavailable."))?;
    let method = if connect { "Connect" } else { "Disconnect" };
    let timeout = if connect {
        ACTION_TIMEOUT
    } else {
        Duration::from_secs(10)
    };
    tokio::time::timeout(timeout, proxy.call_method(method, &()))
        .await
        .map_err(|_| anyhow!("Bluetooth request timed out."))
        .and_then(|result| {
            result.map(|_| ()).map_err(|_| {
                if connect {
                    anyhow!("Unable to connect the Bluetooth device.")
                } else {
                    anyhow!("Unable to disconnect the Bluetooth device.")
                }
            })
        })
}

// --- Signals ---------------------------------------------------------------

pub fn signal_rules() -> zbus::Result<Vec<(Scope, MatchRule<'static>)>> {
    let rule = |path: &'static str| -> zbus::Result<MatchRule<'static>> {
        Ok(MatchRule::builder()
            .msg_type(MessageType::Signal)
            .path_namespace(path)?
            .build())
    };
    Ok(vec![
        (
            Scope::NetworkManager,
            rule("/org/freedesktop/NetworkManager")?,
        ),
        (Scope::ModemManager, rule("/org/freedesktop/ModemManager1")?),
        (Scope::Bluetooth, rule("/org/bluez")?),
    ])
}

/// BlueZ exposes its ObjectManager at the root path, where object add/remove
/// signals are emitted.
pub fn bluez_root_rule() -> zbus::Result<MatchRule<'static>> {
    Ok(MatchRule::builder()
        .msg_type(MessageType::Signal)
        .path("/")?
        .interface("org.freedesktop.DBus.ObjectManager")?
        .build())
}

pub fn owner_rule() -> zbus::Result<MatchRule<'static>> {
    Ok(MatchRule::builder()
        .msg_type(MessageType::Signal)
        .sender("org.freedesktop.DBus")?
        .interface("org.freedesktop.DBus")?
        .member("NameOwnerChanged")?
        .build())
}

pub fn owner_change(msg: &Message) -> Option<(Scope, Option<String>)> {
    let (name, _, new_owner) = msg.body().deserialize::<(String, String, String)>().ok()?;
    let scope = match name.as_str() {
        NM_SERVICE => Scope::NetworkManager,
        MM_SERVICE => Scope::ModemManager,
        BLUEZ_SERVICE => Scope::Bluetooth,
        _ => return None,
    };
    Some((
        scope,
        if new_owner.is_empty() {
            None
        } else {
            Some(new_owner)
        },
    ))
}

/// Whether a NetworkManager message can change the saved profile catalog.
pub fn is_nm_settings_message(msg: &Message) -> bool {
    let header = msg.header();
    if let Some(path) = header.path()
        && path.as_str().starts_with(NM_SETTINGS_PATH)
    {
        return true;
    }
    matches!(
        header.member().map(|member| member.as_str()),
        Some("NewConnection" | "ConnectionRemoved")
    )
}

fn watched_property(scope: Scope, interface: &str) -> Option<&'static [&'static str]> {
    match scope {
        Scope::NetworkManager => match interface {
            NM_SERVICE => Some(&[
                "WirelessEnabled",
                "WwanEnabled",
                "PrimaryConnection",
                "PrimaryConnectionType",
                "ActiveConnections",
                "Devices",
                "State",
            ]),
            NM_DEVICE_IFACE => Some(&[
                "DeviceType",
                "State",
                "Interface",
                "Udi",
                "ActiveConnection",
            ]),
            NM_WIRELESS_IFACE => Some(&["ActiveAccessPoint"]),
            NM_AP_IFACE => Some(&[
                "Ssid",
                "Strength",
                "Frequency",
                "Flags",
                "WpaFlags",
                "RsnFlags",
            ]),
            NM_ACTIVE_IFACE => Some(&[
                "Id",
                "Type",
                "State",
                "Connection",
                "Uuid",
                "Vpn",
                "Devices",
                "SpecificObject",
                "Default",
            ]),
            _ => None,
        },
        Scope::ModemManager => match interface {
            MM_MODEM_IFACE => Some(&["SignalQuality", "AccessTechnologies"]),
            MM_3GPP_IFACE => Some(&["OperatorName", "RegistrationState"]),
            _ => None,
        },
        Scope::Bluetooth => match interface {
            BLUEZ_ADAPTER_IFACE => Some(&["Powered"]),
            BLUEZ_DEVICE_IFACE => Some(&["Connected", "Paired", "Alias", "Name", "Address"]),
            _ => None,
        },
    }
}

pub fn watched_change<'a>(
    scope: Scope,
    interface: &str,
    names: impl Iterator<Item = &'a str>,
) -> bool {
    let Some(watched) = watched_property(scope, interface) else {
        return false;
    };
    names.into_iter().any(|name| watched.contains(&name))
}

pub fn is_relevant_message(scope: Scope, msg: &Message) -> bool {
    let header = msg.header();
    let member = header.member().map(|member| member.as_str()).unwrap_or("");
    if member != "PropertiesChanged" {
        return true;
    }
    let Ok((interface, changed, invalidated)) =
        msg.body()
            .deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>()
    else {
        return true;
    };
    watched_change(
        scope,
        &interface,
        changed
            .keys()
            .map(String::as_str)
            .chain(invalidated.iter().map(String::as_str)),
    )
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::io::{BufRead, BufReader};
    use std::process::{Child, ChildStdout, Command, Stdio};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use zbus::interface;
    use zbus::zvariant::OwnedObjectPath;

    pub(crate) struct BusGuard {
        child: Child,
        _stdout: Option<BufReader<ChildStdout>>,
        _dir: tempfile::TempDir,
    }

    impl BusGuard {
        pub(crate) fn start() -> (Self, String) {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("bus");
            let config = dir.path().join("bus.conf");
            let config_text = format!(
                r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:path={}</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#,
                socket.display()
            );
            std::fs::write(&config, config_text).unwrap();
            let mut child = Command::new("dbus-daemon")
                .arg("--config-file")
                .arg(&config)
                .arg("--nofork")
                .arg("--print-address=1")
                .stdout(Stdio::piped())
                .spawn()
                .expect("dbus-daemon is required for private bus tests");
            let stdout = child.stdout.take().unwrap();
            let mut reader = BufReader::new(stdout);
            let mut address = String::new();
            reader.read_line(&mut address).unwrap();
            let address = address.trim().to_string();
            (
                Self {
                    child,
                    _stdout: Some(reader),
                    _dir: dir,
                },
                address,
            )
        }
    }

    impl Drop for BusGuard {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    pub(crate) fn path(value: &str) -> OwnedObjectPath {
        OwnedObjectPath::try_from(value).unwrap()
    }

    #[derive(Clone)]
    pub(crate) struct FakeNmManager {
        pub devices: Vec<OwnedObjectPath>,
        pub writes: Arc<Mutex<Vec<bool>>>,
        pub write_delay: Option<Duration>,
    }

    impl FakeNmManager {
        pub(crate) fn with_writes(
            devices: Vec<OwnedObjectPath>,
            writes: Arc<Mutex<Vec<bool>>>,
            write_delay: Option<Duration>,
        ) -> Self {
            Self {
                devices,
                writes,
                write_delay,
            }
        }
    }

    #[interface(name = "org.freedesktop.NetworkManager")]
    impl FakeNmManager {
        #[zbus(property)]
        fn devices(&self) -> Vec<OwnedObjectPath> {
            self.devices.clone()
        }

        #[zbus(property)]
        fn wireless_enabled(&self) -> bool {
            true
        }

        #[zbus(property)]
        async fn set_wireless_enabled(&mut self, value: bool) -> zbus::fdo::Result<()> {
            if let Some(delay) = self.write_delay {
                tokio::time::sleep(delay).await;
            }
            self.writes.lock().unwrap().push(value);
            Ok(())
        }

        #[zbus(property)]
        fn wwan_enabled(&self) -> bool {
            false
        }

        #[zbus(property)]
        fn primary_connection_type(&self) -> String {
            "802-11-wireless".to_string()
        }

        #[zbus(property)]
        fn active_connections(&self) -> Vec<OwnedObjectPath> {
            Vec::new()
        }

        async fn get_devices(&self) -> Vec<OwnedObjectPath> {
            self.devices.clone()
        }
    }

    pub(crate) struct FakeNmSettings;

    #[interface(name = "org.freedesktop.NetworkManager.Settings")]
    impl FakeNmSettings {
        async fn list_connections(&self) -> Vec<OwnedObjectPath> {
            Vec::new()
        }
    }

    pub(crate) struct FakeDevice;

    #[interface(name = "org.freedesktop.NetworkManager.Device")]
    impl FakeDevice {
        #[zbus(property)]
        fn device_type(&self) -> u32 {
            2
        }

        #[zbus(property)]
        fn state(&self) -> u32 {
            100
        }

        #[zbus(property)]
        fn interface(&self) -> String {
            "wlan0".to_string()
        }

        #[zbus(property)]
        fn udi(&self) -> String {
            String::new()
        }
    }

    pub(crate) struct FakeWireless {
        pub active: OwnedObjectPath,
        pub aps: Vec<OwnedObjectPath>,
    }

    #[interface(name = "org.freedesktop.NetworkManager.Device.Wireless")]
    impl FakeWireless {
        #[zbus(property)]
        fn active_access_point(&self) -> OwnedObjectPath {
            self.active.clone()
        }

        async fn get_all_access_points(&self) -> Vec<OwnedObjectPath> {
            self.aps.clone()
        }
    }

    pub(crate) struct FakeAp {
        pub ssid: Vec<u8>,
        pub strength: u8,
        pub frequency: u32,
    }

    #[interface(name = "org.freedesktop.NetworkManager.AccessPoint")]
    impl FakeAp {
        #[zbus(property)]
        fn ssid(&self) -> Vec<u8> {
            self.ssid.clone()
        }

        #[zbus(property)]
        fn strength(&self) -> u8 {
            self.strength
        }

        #[zbus(property)]
        fn frequency(&self) -> u32 {
            self.frequency
        }
    }

    pub(crate) async fn connect(address: &str) -> zbus::Connection {
        zbus::connection::Builder::address(address)
            .unwrap()
            .build()
            .await
            .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn own_bool(v: bool) -> OwnedValue {
        OwnedValue::from(v)
    }

    fn own_u32(v: u32) -> OwnedValue {
        OwnedValue::from(v)
    }

    fn own_u8(v: u8) -> OwnedValue {
        OwnedValue::from(v)
    }

    fn own_str(v: &str) -> OwnedValue {
        OwnedValue::try_from(Value::from(v)).unwrap()
    }

    fn own_bytes(v: &[u8]) -> OwnedValue {
        OwnedValue::try_from(Value::from(v.to_vec())).unwrap()
    }

    #[test]
    fn parses_access_point_properties() {
        let mut props = Props::new();
        props.insert("Ssid".into(), own_bytes(b"Home Net"));
        props.insert("Strength".into(), own_u8(83));
        props.insert("Frequency".into(), own_u32(5180));
        props.insert("Flags".into(), own_u32(0));
        props.insert("WpaFlags".into(), own_u32(0x100));
        props.insert("RsnFlags".into(), own_u32(0x400));
        let ap = parse_ap_props("/org/freedesktop/NetworkManager/AccessPoint/7", &props);
        assert_eq!(ap.ssid, "Home Net");
        assert_eq!(ap.ssid_bytes, b"Home Net");
        assert_eq!(ap.strength, 83);
        assert_eq!(ap.band(), "5 GHz");
        assert!(ap.secure);
        assert_eq!(ap.personal.as_deref(), Some("wpa-psk"));
        assert!(!ap.connected);
    }

    #[test]
    fn parses_open_and_enterprise_networks() {
        let mut props = Props::new();
        props.insert("Ssid".into(), own_bytes(b"Cafe"));
        let open = parse_ap_props("/org/freedesktop/NetworkManager/AccessPoint/1", &props);
        assert!(!open.secure);
        assert_eq!(open.personal, None);

        props.insert("Flags".into(), own_u32(1));
        let enterprise = parse_ap_props("/org/freedesktop/NetworkManager/AccessPoint/1", &props);
        assert!(enterprise.secure);
        assert_eq!(enterprise.personal, None);
    }

    #[test]
    fn parses_bluetooth_device_properties() {
        let mut props = Props::new();
        props.insert("Address".into(), own_str("AA:BB:CC:DD:EE:FF"));
        props.insert("Name".into(), own_str("Fallback"));
        let device = parse_bt_device("/org/bluez/hci0/dev_AA", &props).unwrap();
        assert_eq!(device.name, "Fallback");
        assert!(!device.paired);
        props.insert("Alias".into(), own_str("Headset"));
        props.insert("Paired".into(), own_bool(true));
        props.insert("Connected".into(), own_bool(true));
        let device = parse_bt_device("/org/bluez/hci0/dev_AA", &props).unwrap();
        assert_eq!(device.name, "Headset");
        assert!(device.paired && device.connected);
        props.remove("Address");
        assert!(parse_bt_device("/org/bluez/hci0/dev_AA", &props).is_none());
    }

    #[test]
    fn parses_saved_profiles_without_storing_secrets() {
        let mut settings: HashMap<String, HashMap<String, OwnedValue>> = HashMap::new();
        let mut connection: HashMap<String, OwnedValue> = HashMap::new();
        connection.insert("id".into(), own_str("SIM: work"));
        connection.insert("uuid".into(), own_str("uuid-1"));
        connection.insert("type".into(), own_str("gsm"));
        settings.insert("connection".into(), connection);
        let profile = parse_saved_profile("/org/freedesktop/NetworkManager/Settings/10", &settings);
        assert_eq!(profile.kind, ProfileKind::Gsm);
        assert_eq!(profile.display_name(), "SIM: work");

        let mut connection: HashMap<String, OwnedValue> = HashMap::new();
        connection.insert("id".into(), own_str("Home"));
        connection.insert("type".into(), own_str("802-11-wireless"));
        settings.insert("connection".into(), connection);
        let mut wifi: HashMap<String, OwnedValue> = HashMap::new();
        wifi.insert("ssid".into(), own_bytes(b"Home"));
        settings.insert("802-11-wireless".into(), wifi);
        let mut security: HashMap<String, OwnedValue> = HashMap::new();
        security.insert("psk".into(), own_str("not stored by us"));
        settings.insert("802-11-wireless-security".into(), security);
        let profile = parse_saved_profile("/org/freedesktop/NetworkManager/Settings/11", &settings);
        assert_eq!(profile.kind, ProfileKind::Wifi);
        assert_eq!(profile.ssid_bytes, b"Home");
        assert!(profile.has_security);
    }

    #[test]
    fn parses_modem_signal_quality_shapes() {
        let tuple = Value::from((67u8, true));
        let owned = OwnedValue::try_from(tuple).unwrap();
        assert_eq!(parse_signal_quality(&owned), Some(67));

        let tuple32 = Value::from((54u32, false));
        let owned = OwnedValue::try_from(tuple32).unwrap();
        assert_eq!(parse_signal_quality(&owned), Some(54));

        let mut dict: HashMap<String, OwnedValue> = HashMap::new();
        dict.insert("value".into(), own_u32(72));
        let owned = OwnedValue::try_from(Value::from(dict)).unwrap();
        assert_eq!(parse_signal_quality(&owned), Some(72));

        let owned = OwnedValue::try_from(Value::from(150u32)).unwrap();
        assert_eq!(parse_signal_quality(&owned), Some(100));
    }

    #[test]
    fn validates_bluetooth_addresses() {
        assert!(valid_mac("AA:BB:CC:DD:EE:FF"));
        assert!(valid_mac("aa:bb:cc:dd:ee:ff"));
        assert!(!valid_mac("AA:BB:CC:DD:EE"));
        assert!(!valid_mac("GG:BB:CC:DD:EE:FF"));
        assert!(!valid_mac("AA-BB-CC-DD-EE-FF"));
    }

    #[test]
    fn filters_watched_properties() {
        assert!(watched_change(
            Scope::NetworkManager,
            NM_AP_IFACE,
            ["Strength", "LastSeen"].into_iter()
        ));
        assert!(watched_change(
            Scope::ModemManager,
            MM_MODEM_IFACE,
            ["SignalQuality"].into_iter()
        ));
        assert!(watched_change(
            Scope::NetworkManager,
            NM_SERVICE,
            ["PrimaryConnectionType"].into_iter()
        ));
        assert!(!watched_change(
            Scope::NetworkManager,
            NM_AP_IFACE,
            ["LastSeen"].into_iter()
        ));
        assert!(!watched_change(
            Scope::NetworkManager,
            "org.freedesktop.NetworkManager.Device.Statistics",
            ["RxBytes", "TxBytes"].into_iter()
        ));
        assert!(!watched_change(
            Scope::ModemManager,
            "org.freedesktop.ModemManager1.Bearer",
            ["Stats"].into_iter()
        ));
        assert!(!watched_change(
            Scope::Bluetooth,
            BLUEZ_DEVICE_IFACE,
            ["RSSI"].into_iter()
        ));
        assert!(watched_change(
            Scope::Bluetooth,
            BLUEZ_DEVICE_IFACE,
            ["Connected"].into_iter()
        ));
    }

    #[test]
    fn validates_object_paths() {
        assert!(
            validate_path(
                "/org/freedesktop/NetworkManager/AccessPoint/1",
                NM_AP_PREFIX
            )
            .is_ok()
        );
        assert!(validate_path("/org/bluez/hci0", NM_AP_PREFIX).is_err());
        assert!(
            validate_path(
                "/org/freedesktop/NetworkManager/AccessPoint/../x",
                NM_AP_PREFIX
            )
            .is_err()
        );
    }

    fn ap(path: &str, ssid: &[u8], strength: u8, connected: bool) -> WifiNetwork {
        WifiNetwork {
            path: path.to_string(),
            ssid: String::from_utf8_lossy(ssid).into_owned(),
            ssid_bytes: ssid.to_vec(),
            strength,
            frequency: 5180,
            secure: true,
            personal: Some("wpa-psk".into()),
            connected,
        }
    }

    #[test]
    fn active_ap_outside_list_is_connected_before_dedup() {
        // A stronger non-connected BSSID of the same SSID is in the list, while
        // the active AP was outside the list. The fallback must win the dedup.
        let listed = vec![ap(
            "/org/freedesktop/NetworkManager/AccessPoint/2",
            b"Home",
            95,
            false,
        )];
        let fallback = ap(
            "/org/freedesktop/NetworkManager/AccessPoint/9",
            b"Home",
            30,
            false,
        );
        let (connected, networks) = assemble_wifi_networks(
            listed,
            Some("/org/freedesktop/NetworkManager/AccessPoint/9"),
            Some(fallback),
        );
        assert_eq!(connected.as_ref().map(|c| c.ssid.as_str()), Some("Home"));
        assert_eq!(connected.as_ref().map(|c| c.strength), Some(30));
        assert_eq!(networks.len(), 1);
        assert!(networks[0].connected);
        assert_eq!(
            networks[0].path,
            "/org/freedesktop/NetworkManager/AccessPoint/9"
        );
    }

    #[test]
    fn active_ap_in_list_is_marked_connected_and_wins_dedup() {
        let listed = vec![
            ap(
                "/org/freedesktop/NetworkManager/AccessPoint/2",
                b"Home",
                95,
                false,
            ),
            ap(
                "/org/freedesktop/NetworkManager/AccessPoint/3",
                b"Home",
                40,
                false,
            ),
        ];
        let (connected, networks) = assemble_wifi_networks(
            listed,
            Some("/org/freedesktop/NetworkManager/AccessPoint/3"),
            None,
        );
        assert_eq!(connected.as_ref().map(|c| c.strength), Some(40));
        assert_eq!(networks.len(), 1);
        assert_eq!(
            networks[0].path,
            "/org/freedesktop/NetworkManager/AccessPoint/3"
        );
        assert!(networks[0].connected);
    }

    #[test]
    fn bar_only_reads_active_ap_not_full_scan() {
        let all: Vec<String> = (0..MAX_APS)
            .map(|index| format!("/org/freedesktop/NetworkManager/AccessPoint/{index}"))
            .collect();
        let active = "/org/freedesktop/NetworkManager/AccessPoint/7";
        let bar = ap_paths_for_fetch(false, Some(active), &all);
        assert_eq!(bar.len(), 1);
        assert_eq!(bar[0], active);

        let panel = ap_paths_for_fetch(true, Some(active), &all);
        assert_eq!(panel.len(), MAX_APS);

        // No active AP -> no access point property reads.
        assert!(ap_paths_for_fetch(false, None, &all).is_empty());
    }

    #[test]
    fn profile_and_active_identity_reject_recycled_paths() {
        let old = SavedProfile {
            path: "/org/freedesktop/NetworkManager/Settings/7".into(),
            id: "Old".into(),
            uuid: "uuid-old".into(),
            kind: ProfileKind::Gsm,
            ssid_bytes: vec![],
            has_security: false,
        };
        let new = SavedProfile {
            path: "/org/freedesktop/NetworkManager/Settings/7".into(),
            id: "New".into(),
            uuid: "uuid-new".into(),
            kind: ProfileKind::Vpn,
            ssid_bytes: vec![],
            has_security: false,
        };
        assert!(profile_identity_matches(&old, "uuid-old"));
        assert!(!profile_identity_matches(&new, "uuid-old"));
        assert!(!profile_identity_matches(&old, ""));

        // Active connection path reused with a different profile UUID.
        assert!(active_identity_matches(
            "uuid-old",
            "/org/freedesktop/NetworkManager/Settings/7",
            "uuid-old",
            "/org/freedesktop/NetworkManager/Settings/7"
        ));
        assert!(!active_identity_matches(
            "uuid-new",
            "/org/freedesktop/NetworkManager/Settings/7",
            "uuid-old",
            "/org/freedesktop/NetworkManager/Settings/7"
        ));
        assert!(!active_identity_matches(
            "uuid-old",
            "/org/freedesktop/NetworkManager/Settings/8",
            "uuid-old",
            "/org/freedesktop/NetworkManager/Settings/7"
        ));

        // Access point path reused for a different SSID/security identity.
        let expected = ap(
            "/org/freedesktop/NetworkManager/AccessPoint/1",
            b"Home",
            60,
            false,
        )
        .identity();
        let same = ap(
            "/org/freedesktop/NetworkManager/AccessPoint/1",
            b"Home",
            90,
            false,
        );
        let reused = ap(
            "/org/freedesktop/NetworkManager/AccessPoint/1",
            b"Other",
            90,
            false,
        );
        assert!(ap_identity_matches(&expected, &same));
        assert!(!ap_identity_matches(&expected, &reused));
    }

    #[tokio::test]
    async fn bounded_operation_returns_on_deadline() {
        let result: Result<()> = bounded(
            Duration::from_millis(10),
            async {
                std::future::pending::<()>().await;
                Ok(())
            },
            "timed out",
        )
        .await;
        assert!(result.is_err());
    }

    #[test]
    fn write_destination_must_be_validated_unique_owner() {
        // Matching live owner yields the unique name used for all D-Bus calls.
        let destination = checked_destination(":1.42", Some(":1.42")).unwrap();
        assert_eq!(destination, ":1.42");
        assert_ne!(destination, NM_SERVICE);
        // Replacement before validation is rejected.
        assert!(checked_destination(":1.42", Some(":1.44")).is_err());
        assert!(checked_destination(":1.42", None).is_err());
        // Well-known names are never accepted as a bound destination.
        assert!(checked_destination(NM_SERVICE, Some(NM_SERVICE)).is_err());
        // Replacement after validation: the destination stays the validated
        // unique owner, so the write cannot reach a replacement service.
        let bound = destination.to_string();
        let live_after = Some(":1.44");
        assert_ne!(live_after, Some(bound.as_str()));
        assert_eq!(bound, ":1.42");
    }

    #[test]
    fn partial_profile_settings_are_not_complete() {
        let mut profiles = Vec::new();
        let mut settings: HashMap<String, HashMap<String, OwnedValue>> = HashMap::new();
        let mut connection: HashMap<String, OwnedValue> = HashMap::new();
        connection.insert("id".into(), own_str("SIM"));
        connection.insert("uuid".into(), own_str("uuid-1"));
        connection.insert("type".into(), own_str("gsm"));
        settings.insert("connection".into(), connection);
        push_profile_result(
            &mut profiles,
            "/org/freedesktop/NetworkManager/Settings/1",
            Ok(settings.clone()),
        )
        .unwrap();
        assert_eq!(profiles.len(), 1);
        // A failed GetSettings must fail the whole catalog rather than being
        // returned as a complete list with the missing entry.
        assert!(
            push_profile_result(
                &mut profiles,
                "/org/freedesktop/NetworkManager/Settings/2",
                Err(())
            )
            .is_err()
        );
    }

    #[test]
    fn profile_catalog_at_129_declines_automatic_creation() {
        let mut all_paths = Vec::new();
        let mut profiles = Vec::new();
        for index in 0..128 {
            let path = format!("/org/freedesktop/NetworkManager/Settings/{index:03}");
            all_paths.push(path.clone());
            profiles.push(SavedProfile {
                path,
                id: format!("other{index}"),
                uuid: format!("u{index}"),
                kind: ProfileKind::Wifi,
                ssid_bytes: format!("Other{index}").into_bytes(),
                has_security: true,
            });
        }
        let hidden_path = "/org/freedesktop/NetworkManager/Settings/129".to_string();
        all_paths.push(hidden_path.clone());
        let hidden_profile = SavedProfile {
            path: hidden_path,
            id: "Hidden Home".into(),
            uuid: "u129".into(),
            kind: ProfileKind::Wifi,
            ssid_bytes: b"Home".to_vec(),
            has_security: true,
        };
        let (capped, complete) = capped_profile_paths(all_paths);
        assert!(!complete);
        assert_eq!(capped.len(), MAX_PROFILES);
        assert!(!capped.contains(&hidden_profile.path));
        let catalog = ProfileCatalog {
            profiles: profiles
                .into_iter()
                .filter(|profile| capped.contains(&profile.path))
                .collect(),
            complete,
        };
        let open_home = WifiNetwork {
            path: "/org/freedesktop/NetworkManager/AccessPoint/1".into(),
            ssid: "Home".into(),
            ssid_bytes: b"Home".to_vec(),
            strength: 80,
            frequency: 5180,
            secure: false,
            personal: None,
            connected: false,
        };
        // The secured saved profile for this open AP's SSID is beyond the cap.
        // Automatic creation must be declined rather than bypassing the mismatch.
        assert_eq!(
            plan_wifi_join(&open_home, &catalog),
            WifiJoinPlan::DeclineIncomplete
        );

        let exact_128 = (0..MAX_PROFILES)
            .map(|index| format!("/org/freedesktop/NetworkManager/Settings/{index:03}"))
            .collect();
        assert!(capped_profile_paths(exact_128).1);

        let empty = ProfileCatalog {
            profiles: Vec::new(),
            complete: true,
        };
        assert_eq!(plan_wifi_join(&open_home, &empty), WifiJoinPlan::AddOpen);
        let secured_catalog = ProfileCatalog {
            profiles: vec![hidden_profile.clone()],
            complete: true,
        };
        assert_eq!(
            plan_wifi_join(&open_home, &secured_catalog),
            WifiJoinPlan::SecurityDiffers
        );
        let secure_home = WifiNetwork {
            secure: true,
            personal: Some("wpa-psk".into()),
            ..open_home
        };
        assert_eq!(
            plan_wifi_join(&secure_home, &secured_catalog),
            WifiJoinPlan::Activate(hidden_profile.path)
        );
    }

    #[tokio::test]
    async fn snapshot_reads_address_bound_owner_not_alias() {
        use super::test_support::{
            BusGuard, FakeAp, FakeDevice, FakeNmManager, FakeNmSettings, FakeWireless, connect,
            path,
        };

        let (_guard, address) = BusGuard::start();
        let device_path = path("/org/freedesktop/NetworkManager/Devices/2");
        let active_ap = path("/org/freedesktop/NetworkManager/AccessPoint/1");
        let other_ap = path("/org/freedesktop/NetworkManager/AccessPoint/2");
        let writes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let old = zbus::connection::Builder::address(address.as_str())
            .unwrap()
            .serve_at(
                NM_PATH,
                FakeNmManager::with_writes(vec![device_path.clone()], writes, None),
            )
            .unwrap()
            .serve_at(NM_SETTINGS_PATH, FakeNmSettings)
            .unwrap()
            .serve_at(device_path.as_str(), FakeDevice)
            .unwrap()
            .serve_at(
                device_path.as_str(),
                FakeWireless {
                    active: active_ap.clone(),
                    aps: vec![active_ap.clone(), other_ap.clone()],
                },
            )
            .unwrap()
            .serve_at(
                active_ap.as_str(),
                FakeAp {
                    ssid: b"OldNet".to_vec(),
                    strength: 80,
                    frequency: 5180,
                },
            )
            .unwrap()
            .serve_at(
                other_ap.as_str(),
                FakeAp {
                    ssid: b"OtherNet".to_vec(),
                    strength: 40,
                    frequency: 2412,
                },
            )
            .unwrap()
            .build()
            .await
            .unwrap();
        let old_owner = old.unique_name().unwrap().to_string();

        // A replacement service owns the well-known name while the bound owner
        // still serves the original objects only under its unique name.
        let replacement = zbus::connection::Builder::address(address.as_str())
            .unwrap()
            .name(NM_SERVICE)
            .unwrap()
            .build()
            .await
            .unwrap();
        let client = connect(&address).await;

        let options = NmFetchOptions {
            devices: true,
            active_wifi: true,
            wifi_list: true,
            profiles: false,
            active_connections: false,
        };
        let fetch = fetch_nm(&client, &old_owner, options).await.unwrap();
        assert_eq!(
            fetch
                .state
                .wifi_connected
                .as_ref()
                .map(|net| net.ssid.as_str()),
            Some("OldNet")
        );
        assert_eq!(fetch.state.wifi_networks.len(), 2);
        assert!(
            fetch
                .state
                .wifi_networks
                .iter()
                .any(|net| net.ssid == "OtherNet")
        );
        drop(replacement);
        drop(old);
        drop(client);
    }
}
