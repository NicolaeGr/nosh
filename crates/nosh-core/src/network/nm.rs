//! The NetworkManager D-Bus backend.
//!
//! One `GetManagedObjects` call returns devices, access points, and active
//! connections. Connection profiles need one `GetSettings` call each because
//! the settings objects expose no properties, so they are cached and read again
//! only after a settings signal. While the access point list is not shown,
//! strength updates of other access points are not even a change. The service
//! debounces the rest, so a burst of signals costs one round of calls.
//!
//! Nothing here scans on a timer. `RequestScan` is only called from `scan_wifi`,
//! and the device's `LastScan` property tells when that scan finished.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::Read;
use std::net::Ipv4Addr;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use async_channel::Sender;
use async_trait::async_trait;
use tokio::sync::OnceCell;
use zbus::message::Type;
use zbus::MatchRule;
use zbus::{OwnedObjectPath, OwnedVariant, Variant};

use crate::error::BackendError;
use crate::network::backend::{NetworkBackend, NetworkBackendEvent};
use crate::network::model::{
    group_access_points, security_from_flags, ssid_to_utf8, AccessPointModel, ActivationFailure,
    ActivationTarget, AirplaneModeModel, Connectivity, DeviceState, NetworkModel, SecurityType,
    VpnKind, VpnModel, VpnProfileModel, WifiMode, WifiModel, WiredDeviceModel,
};
use crate::network::rfkill::{self, RfkillDevice};

pub const NM_SERVICE: &str = "org.freedesktop.NetworkManager";
pub const NM_PATH: &str = "/org/freedesktop/NetworkManager";
/// NetworkManager exports its object manager at `/org/freedesktop`, not at the
/// NetworkManager root object.
pub const NM_OBJECT_MANAGER_PATH: &str = "/org/freedesktop";
pub const NM_INTERFACE: &str = "org.freedesktop.NetworkManager";
pub const NM_SETTINGS_PATH: &str = "/org/freedesktop/NetworkManager/Settings";
pub const NM_SETTINGS_INTERFACE: &str = "org.freedesktop.NetworkManager.Settings";
pub const NM_CONNECTION_INTERFACE: &str = "org.freedesktop.NetworkManager.Settings.Connection";
pub const NM_DEVICE_INTERFACE: &str = "org.freedesktop.NetworkManager.Device";
pub const NM_WIRELESS_INTERFACE: &str = "org.freedesktop.NetworkManager.Device.Wireless";
pub const NM_WIRED_INTERFACE: &str = "org.freedesktop.NetworkManager.Device.Wired";
pub const NM_AP_INTERFACE: &str = "org.freedesktop.NetworkManager.AccessPoint";
pub const NM_ACTIVE_INTERFACE: &str = "org.freedesktop.NetworkManager.Connection.Active";
pub const NM_IP4_INTERFACE: &str = "org.freedesktop.NetworkManager.IP4Config";
pub const OBJECT_MANAGER_INTERFACE: &str = "org.freedesktop.DBus.ObjectManager";
pub const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";
pub const DBUS_SERVICE: &str = "org.freedesktop.DBus";
pub const DBUS_PATH: &str = "/org/freedesktop/DBus";
pub const DBUS_INTERFACE: &str = "org.freedesktop.DBus";

const DEVICE_TYPE_ETHERNET: u32 = 1;
const DEVICE_TYPE_WIFI: u32 = 2;
const DEVICE_TYPE_WWAN: u32 = 8;

/// `NM_ACTIVATION_STATE_FLAG_EXTERNAL` from `nm-dbus-interface.h`.
const ACTIVE_CONNECTION_EXTERNAL: u32 = 0x80;

/// `NM_DEVICE_STATE_ACTIVATED` and `NM_DEVICE_STATE_FAILED`.
const DEVICE_STATE_ACTIVATED: u32 = 100;
const DEVICE_STATE_FAILED: u32 = 120;

/// `NM_ACTIVE_CONNECTION_STATE_ACTIVATED` and `..._DEACTIVATED`.
const ACTIVE_STATE_ACTIVATED: u32 = 2;
const ACTIVE_STATE_DEACTIVATED: u32 = 4;

/// How many ended active connections to remember for an activation whose
/// reply has not been handled yet.
const ENDED_ACTIVATIONS: usize = 8;

type Interfaces = HashMap<String, HashMap<String, OwnedVariant>>;
type ManagedObjects = HashMap<OwnedObjectPath, Interfaces>;
type SettingsMap = HashMap<String, HashMap<String, OwnedVariant>>;

/// Reads and writes network state over the system bus.
pub struct NetworkManagerBackend {
    connection: OnceCell<zbus::Connection>,
    rfkill_root: PathBuf,
    disabled_wired: Mutex<HashSet<String>>,
    airplane_saved: Mutex<Option<AirplaneSaved>>,
    vpn_failures: Mutex<HashMap<String, String>>,
    /// Connection profiles, until a settings signal says they changed.
    profiles: Mutex<Option<Vec<ConnectionProfile>>>,
    /// Bumped by every settings signal, so a read that raced one is not cached.
    profiles_generation: AtomicU64,
    /// Whether the last read asked for access points, and which one is active.
    /// The watch uses both to drop strength updates nobody sees.
    details: AtomicBool,
    active_ap: Mutex<Option<OwnedObjectPath>>,
    activations: Mutex<Activations>,
}

/// The connections this shell started that are still coming up.
/// NetworkManager accepts an activation first and reports its failure later,
/// in a signal.
#[derive(Debug, Default)]
struct Activations {
    /// The Wi-Fi device and the SSID it is connecting to.
    wifi: Option<(OwnedObjectPath, Vec<u8>)>,
    /// VPN profile UUIDs by active connection path.
    vpns: HashMap<OwnedObjectPath, String>,
    /// Active connections that ended and were not in `vpns`, with the reason.
    /// The signal can be handled before the reply that names the path.
    ended: VecDeque<(String, u32)>,
}

impl Activations {
    /// A device's `StateChanged`.
    fn device_changed(&mut self, path: &str, state: u32, reason: u32) -> Option<ActivationFailure> {
        if self.wifi.as_ref()?.0.as_str() != path {
            return None;
        }
        match state {
            DEVICE_STATE_ACTIVATED => {
                self.wifi = None;
                None
            }
            DEVICE_STATE_FAILED => {
                let (_, ssid) = self.wifi.take()?;
                Some(ActivationFailure::wifi(ssid, reason))
            }
            _ => None,
        }
    }

    /// An active connection's `StateChanged`.
    fn active_changed(&mut self, path: &str, state: u32, reason: u32) -> Option<ActivationFailure> {
        if !matches!(state, ACTIVE_STATE_ACTIVATED | ACTIVE_STATE_DEACTIVATED) {
            return None;
        }
        let known = self.vpns.keys().find(|key| key.as_str() == path).cloned();
        let uuid = known.and_then(|key| self.vpns.remove(&key));
        if state == ACTIVE_STATE_ACTIVATED {
            return None;
        }
        let Some(uuid) = uuid else {
            if self.ended.len() == ENDED_ACTIVATIONS {
                self.ended.pop_front();
            }
            self.ended.push_back((path.to_string(), reason));
            return None;
        };
        ActivationFailure::vpn(uuid, reason)
    }

    /// Follow a VPN that NetworkManager accepted. Returns the failure when it
    /// has already ended.
    fn vpn_started(&mut self, path: OwnedObjectPath, uuid: &str) -> Option<ActivationFailure> {
        let ended = self
            .ended
            .iter()
            .position(|(ended, _)| ended == path.as_str())
            .and_then(|index| self.ended.remove(index));
        match ended {
            Some((_, reason)) => ActivationFailure::vpn(uuid.to_string(), reason),
            None => {
                self.vpns.insert(path, uuid.to_string());
                None
            }
        }
    }
}

struct AirplaneSaved {
    wireless_enabled: bool,
    wwan_enabled: Option<bool>,
    radios: Vec<(RfkillDevice, bool)>,
}

#[derive(Debug, Clone)]
struct ConnectionProfile {
    path: OwnedObjectPath,
    settings: SettingsMap,
}

impl ConnectionProfile {
    fn connection(&self) -> Option<&HashMap<String, OwnedVariant>> {
        self.settings.get("connection")
    }

    fn kind(&self) -> Option<String> {
        self.connection()
            .and_then(|connection| get_string(connection, "type"))
    }

    fn uuid(&self) -> Option<String> {
        self.connection()
            .and_then(|connection| get_string(connection, "uuid"))
    }

    fn id(&self) -> Option<String> {
        self.connection()
            .and_then(|connection| get_string(connection, "id"))
    }

    fn ssid(&self) -> Option<Vec<u8>> {
        self.settings
            .get("802-11-wireless")
            .and_then(|wireless| get_bytes(wireless, "ssid"))
    }
}

struct ActiveConnection {
    uuid: Option<String>,
    id: Option<String>,
    kind: Option<String>,
    vpn: bool,
    external: bool,
}

impl NetworkManagerBackend {
    pub fn new() -> Self {
        Self::with_rfkill_root(Path::new(rfkill::RFKILL_ROOT))
    }

    pub fn with_rfkill_root(root: &Path) -> Self {
        Self {
            connection: OnceCell::new(),
            rfkill_root: root.to_path_buf(),
            disabled_wired: Mutex::new(HashSet::new()),
            airplane_saved: Mutex::new(None),
            vpn_failures: Mutex::new(HashMap::new()),
            profiles: Mutex::new(None),
            profiles_generation: AtomicU64::new(0),
            details: AtomicBool::new(false),
            active_ap: Mutex::new(None),
            activations: Mutex::new(Activations::default()),
        }
    }

    async fn connection(&self) -> Result<&zbus::Connection, BackendError> {
        self.connection
            .get_or_try_init(|| async {
                zbus::Connection::system()
                    .await
                    .map_err(|error| BackendError::Unavailable(error.to_string()))
            })
            .await
    }

    async fn managed_objects(
        &self,
        connection: &zbus::Connection,
    ) -> Result<ManagedObjects, BackendError> {
        let proxy = zbus::Proxy::new(
            connection,
            NM_SERVICE,
            NM_OBJECT_MANAGER_PATH,
            OBJECT_MANAGER_INTERFACE,
        )
        .await
        .map_err(dbus_error)?;
        proxy
            .call::<_, _, ManagedObjects>("GetManagedObjects", &())
            .await
            .map_err(dbus_error)
    }

    async fn nm_properties(
        &self,
        connection: &zbus::Connection,
    ) -> Result<HashMap<String, OwnedVariant>, BackendError> {
        let proxy = zbus::Proxy::new(connection, NM_SERVICE, NM_PATH, PROPERTIES_INTERFACE)
            .await
            .map_err(dbus_error)?;
        proxy
            .call("GetAll", &(NM_INTERFACE,))
            .await
            .map_err(dbus_error)
    }

    /// The connection profiles, from the cache when no settings signal came
    /// since the last read.
    async fn profiles(
        &self,
        connection: &zbus::Connection,
    ) -> Result<Vec<ConnectionProfile>, BackendError> {
        if let Some(profiles) = self.profiles.lock().ok().and_then(|cache| cache.clone()) {
            return Ok(profiles);
        }
        let generation = self.profiles_generation.load(Ordering::Acquire);
        let profiles = self.read_profiles(connection).await?;
        if self.profiles_generation.load(Ordering::Acquire) == generation {
            if let Ok(mut cache) = self.profiles.lock() {
                *cache = Some(profiles.clone());
            }
        }
        Ok(profiles)
    }

    fn forget_profiles(&self) {
        self.profiles_generation.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut cache) = self.profiles.lock() {
            *cache = None;
        }
    }

    async fn read_profiles(
        &self,
        connection: &zbus::Connection,
    ) -> Result<Vec<ConnectionProfile>, BackendError> {
        let proxy = zbus::Proxy::new(
            connection,
            NM_SERVICE,
            NM_SETTINGS_PATH,
            NM_SETTINGS_INTERFACE,
        )
        .await
        .map_err(dbus_error)?;
        let paths: Vec<OwnedObjectPath> = proxy
            .call("ListConnections", &())
            .await
            .map_err(dbus_error)?;

        let mut profiles = Vec::with_capacity(paths.len());
        for path in paths {
            let proxy = zbus::Proxy::new(
                connection,
                NM_SERVICE,
                path.as_str(),
                NM_CONNECTION_INTERFACE,
            )
            .await
            .map_err(dbus_error)?;
            match proxy.call::<_, _, SettingsMap>("GetSettings", &()).await {
                Ok(settings) => profiles.push(ConnectionProfile { path, settings }),
                Err(error) => {
                    // A profile can disappear between the list and the read.
                    tracing::debug!(%error, "a NetworkManager connection profile could not be read");
                }
            }
        }
        Ok(profiles)
    }

    fn model(
        &self,
        managed: &ManagedObjects,
        values: &HashMap<String, OwnedVariant>,
        profiles: &[ConnectionProfile],
        details: bool,
    ) -> NetworkModel {
        let active = active_connections(managed);
        let saved_ssids: HashSet<Vec<u8>> = profiles
            .iter()
            .filter(|profile| profile.kind().as_deref() == Some("802-11-wireless"))
            .filter_map(|profile| profile.ssid())
            .collect();

        let connectivity = get_u32(values, "Connectivity")
            .map(Connectivity::from_u32)
            .unwrap_or_default();
        let wireless_enabled = get_bool(values, "WirelessEnabled").unwrap_or(false);

        let wifi_path = pick_wifi_device(managed);
        let mut wifi_device: Option<WifiDevice> = None;
        let mut wired = Vec::new();
        let mut wwan_present = false;

        for (path, interfaces) in managed {
            let Some(device) = interfaces.get(NM_DEVICE_INTERFACE) else {
                continue;
            };
            let device_type = get_u32(device, "DeviceType").unwrap_or(0);
            let interface = get_string(device, "Interface").unwrap_or_default();
            let state = DeviceState::from_u32(get_u32(device, "State").unwrap_or(0));
            let active_path = get_object(device, "ActiveConnection");

            match device_type {
                DEVICE_TYPE_WIFI if Some(path) == wifi_path => {
                    let wireless = interfaces.get(NM_WIRELESS_INTERFACE);
                    let active_ap =
                        wireless.and_then(|wireless| get_object(wireless, "ActiveAccessPoint"));
                    let access_points = wireless
                        .and_then(|wireless| get_objects(wireless, "AccessPoints"))
                        .unwrap_or_default();
                    wifi_device = Some(WifiDevice {
                        state,
                        active_ap,
                        access_points,
                    });
                }
                DEVICE_TYPE_ETHERNET => {
                    if !get_bool(device, "Managed").unwrap_or(true) {
                        continue;
                    }
                    let wired_info = interfaces.get(NM_WIRED_INTERFACE);
                    let carrier = wired_info
                        .and_then(|info| get_bool(info, "Carrier"))
                        .unwrap_or(false);
                    let speed = wired_info
                        .and_then(|info| get_u32(info, "Speed"))
                        .unwrap_or(0);
                    let connection_name = active_path
                        .as_ref()
                        .and_then(|path| active.get(path))
                        .and_then(|active| active.id.clone());
                    let ip4_address = ip4_address(managed, device);
                    let enabled = self
                        .disabled_wired
                        .lock()
                        .map(|mut disabled| {
                            // Something else connected it again, for example
                            // nmcli or a cable with autoconnect. Then it is on.
                            if state.is_active() || state.is_busy() {
                                disabled.remove(&interface);
                            }
                            !disabled.contains(&interface)
                        })
                        .unwrap_or(true);
                    let connected = state.is_active();
                    wired.push(WiredDeviceModel {
                        device_path: path.to_string(),
                        interface,
                        state,
                        connected,
                        enabled,
                        carrier,
                        connection_name,
                        ip4_address,
                        speed,
                    });
                }
                DEVICE_TYPE_WWAN => wwan_present = true,
                _ => {}
            }
        }

        wired.sort_by(|left, right| left.interface.cmp(&right.interface));
        if let Ok(mut disabled) = self.disabled_wired.lock() {
            // A device that went away takes its flag with it.
            disabled.retain(|interface| wired.iter().any(|device| &device.interface == interface));
        }

        let radios: Vec<RfkillDevice> = rfkill::read_devices(&self.rfkill_root)
            .unwrap_or_default()
            .into_iter()
            .filter(|radio| radio.kind.is_wireless())
            .collect();
        let wlan_radio = radios
            .iter()
            .any(|radio| radio.kind == rfkill::RfkillKind::Wlan);
        if let Ok(mut active_ap) = self.active_ap.lock() {
            *active_ap = wifi_device
                .as_ref()
                .and_then(|device| device.active_ap.clone());
        }
        let (wifi, _, _) = match &wifi_device {
            Some(device) => {
                let active_info = device
                    .active_ap
                    .as_ref()
                    .and_then(|path| access_point(managed, path));
                let active_ssid = active_info.as_ref().and_then(|info| info.ssid.clone());
                let active_bssid = active_info.as_ref().and_then(|info| info.bssid.clone());
                let active_strength = active_info.as_ref().map(|info| info.strength);

                let access_points = if details {
                    let members = device
                        .access_points
                        .iter()
                        .filter_map(|path| {
                            access_point(managed, path).map(|info| {
                                let security =
                                    security_from_flags(info.flags, info.wpa_flags, info.rsn_flags);
                                let saved = info
                                    .ssid_bytes
                                    .as_ref()
                                    .map(|ssid| saved_ssids.contains(ssid))
                                    .unwrap_or(false);
                                let mut model = info.into_model(security, saved);
                                model.active = device.active_ap.as_ref() == Some(path);
                                model
                            })
                        })
                        .collect();
                    group_access_points(members)
                } else {
                    Vec::new()
                };

                let mut model = WifiModel {
                    available: true,
                    enabled: wireless_enabled,
                    scanning: false,
                    state: device.state,
                    connectivity,
                    active_ssid: active_ssid.clone(),
                    active_bssid: active_bssid.clone(),
                    active_strength,
                    icon_name: String::new(),
                    access_points,
                    details_loaded: details,
                };
                model.compute_icon();
                (model, active_ssid, active_bssid)
            }
            None => {
                let mut model = WifiModel {
                    available: wlan_radio,
                    enabled: wireless_enabled,
                    state: DeviceState::Unavailable,
                    connectivity,
                    ..WifiModel::default()
                };
                model.compute_icon();
                (model, None, None)
            }
        };

        let vpn = vpn_model(profiles, &active, &self.vpn_failures);

        let available = !radios.is_empty() || wifi.available || wwan_present;
        let airplane = AirplaneModeModel {
            available,
            enabled: available
                && airplane_enabled(&radios, wireless_enabled, get_bool(values, "WwanEnabled")),
            transitioning: false,
        };

        NetworkModel {
            available: true,
            connectivity,
            airplane,
            wired,
            wifi,
            vpn,
        }
    }

    async fn set_nm_property(
        &self,
        connection: &zbus::Connection,
        iface: &str,
        name: &str,
        value: Variant<'static>,
    ) -> Result<(), BackendError> {
        let proxy = zbus::Proxy::new(connection, NM_SERVICE, NM_PATH, PROPERTIES_INTERFACE)
            .await
            .map_err(dbus_error)?;
        proxy
            .call::<_, _, ()>("Set", &(iface, name, value))
            .await
            .map_err(dbus_error)
    }

    async fn device_path(
        &self,
        connection: &zbus::Connection,
        device_type: u32,
        interface: Option<&str>,
    ) -> Result<OwnedObjectPath, BackendError> {
        let managed = self.managed_objects(connection).await?;
        if device_type == DEVICE_TYPE_WIFI && interface.is_none() {
            // The same radio the model shows, not the first in hash order.
            if let Some(path) = pick_wifi_device(&managed) {
                return Ok(path.clone());
            }
        }
        for (path, interfaces) in &managed {
            let Some(device) = interfaces.get(NM_DEVICE_INTERFACE) else {
                continue;
            };
            if get_u32(device, "DeviceType") != Some(device_type) {
                continue;
            }
            if let Some(interface) = interface {
                if get_string(device, "Interface").as_deref() != Some(interface) {
                    continue;
                }
            }
            return Ok(path.clone());
        }
        Err(BackendError::Unavailable(match device_type {
            DEVICE_TYPE_WIFI => "no Wi-Fi device".to_string(),
            DEVICE_TYPE_ETHERNET => format!("no wired device {}", interface.unwrap_or("")),
            _ => "device not found".to_string(),
        }))
    }

    async fn activate_connection(
        &self,
        connection: &zbus::Connection,
        profile: &OwnedObjectPath,
        device: &OwnedObjectPath,
    ) -> Result<OwnedObjectPath, BackendError> {
        let proxy = zbus::Proxy::new(connection, NM_SERVICE, NM_PATH, NM_INTERFACE)
            .await
            .map_err(dbus_error)?;
        let specific = null_path();
        proxy
            .call::<_, _, OwnedObjectPath>("ActivateConnection", &(profile, device, &specific))
            .await
            .map_err(dbus_error)
    }

    fn activations(&self) -> MutexGuard<'_, Activations> {
        self.activations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn set_vpn_failure(&self, uuid: &str, reason: Option<String>) {
        if let Ok(mut failures) = self.vpn_failures.lock() {
            match reason {
                Some(reason) => failures.insert(uuid.to_string(), reason),
                None => failures.remove(uuid),
            };
        }
    }

    fn rfkill_radios(&self) -> Vec<(RfkillDevice, bool)> {
        rfkill::read_devices(&self.rfkill_root)
            .unwrap_or_default()
            .into_iter()
            .filter(|device| device.kind.is_wireless())
            .map(|device| {
                let soft = device.soft_blocked;
                (device, soft)
            })
            .collect()
    }
}

impl Default for NetworkManagerBackend {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl NetworkBackend for NetworkManagerBackend {
    fn name(&self) -> &'static str {
        "networkmanager"
    }

    async fn probe(&self) -> Result<(), BackendError> {
        let connection = self.connection().await?;
        self.managed_objects(connection).await.map(|_| ())
    }

    async fn read(&self, details: bool) -> Result<NetworkModel, BackendError> {
        self.details.store(details, Ordering::Relaxed);
        let connection = self.connection().await?;
        let managed = self.managed_objects(connection).await?;
        let values = self.nm_properties(connection).await?;
        let profiles = match self.profiles(connection).await {
            Ok(profiles) => profiles,
            Err(error) => {
                tracing::debug!(%error, "reading NetworkManager connection profiles failed");
                Vec::new()
            }
        };
        Ok(self.model(&managed, &values, &profiles, details))
    }

    async fn set_wifi_enabled(&self, enabled: bool) -> Result<(), BackendError> {
        let connection = self.connection().await?;
        self.set_nm_property(
            connection,
            NM_INTERFACE,
            "WirelessEnabled",
            Variant::from(enabled),
        )
        .await
    }

    async fn scan_wifi(&self) -> Result<(), BackendError> {
        let connection = self.connection().await?;
        let device = self.device_path(connection, DEVICE_TYPE_WIFI, None).await?;
        let proxy = zbus::Proxy::new(
            connection,
            NM_SERVICE,
            device.as_str(),
            NM_WIRELESS_INTERFACE,
        )
        .await
        .map_err(dbus_error)?;
        let options: HashMap<String, OwnedVariant> = HashMap::new();
        proxy
            .call::<_, _, ()>("RequestScan", &(options,))
            .await
            .map_err(dbus_error)
    }

    async fn activate_wifi(
        &self,
        ssid: &[u8],
        password: Option<&str>,
        security: Option<SecurityType>,
    ) -> Result<(), BackendError> {
        let connection = self.connection().await?;
        let device = self.device_path(connection, DEVICE_TYPE_WIFI, None).await?;
        let managed = self.managed_objects(connection).await?;

        let security = security
            .or_else(|| access_point_security(&managed, ssid))
            // Out of range the security is unknown. A password means there is
            // some, and WPA2 is by far the likeliest.
            .unwrap_or(if password.is_some() {
                SecurityType::Wpa2Psk
            } else {
                SecurityType::None
            });

        let profiles = self.profiles(connection).await?;
        let existing = find_wireless_profile(&profiles, ssid);

        if let Some(profile) = existing {
            if let Some(password) = password {
                let mut settings = profile.settings.clone();
                set_wifi_security(&mut settings, security, password)?;
                let proxy = zbus::Proxy::new(
                    connection,
                    NM_SERVICE,
                    profile.path.as_str(),
                    NM_CONNECTION_INTERFACE,
                )
                .await
                .map_err(dbus_error)?;
                proxy
                    .call::<_, _, ()>("Update", &(settings,))
                    .await
                    .map_err(dbus_error)?;
                self.forget_profiles();
            }
            self.activations().wifi = Some((device.clone(), ssid.to_vec()));
            let result = self
                .activate_connection(connection, &profile.path, &device)
                .await;
            if result.is_err() {
                self.activations().wifi = None;
            }
            return result.map(|_| ());
        }

        let settings = wifi_settings(ssid, security, password)?;
        let proxy = zbus::Proxy::new(connection, NM_SERVICE, NM_PATH, NM_INTERFACE)
            .await
            .map_err(dbus_error)?;
        let specific = null_path();
        self.activations().wifi = Some((device.clone(), ssid.to_vec()));
        let result = proxy
            .call::<_, _, (OwnedObjectPath, OwnedObjectPath)>(
                "AddAndActivateConnection",
                &(settings, &device, &specific),
            )
            .await
            .map(|_| ())
            .map_err(dbus_error);
        if result.is_err() {
            self.activations().wifi = None;
        }
        self.forget_profiles();
        result
    }

    async fn forget_wifi(&self, ssid: &[u8]) -> Result<(), BackendError> {
        let connection = self.connection().await?;
        let profiles = self.profiles(connection).await?;
        let mut result = Ok(());
        for profile in wireless_profiles(&profiles, ssid) {
            let proxy = zbus::Proxy::new(
                connection,
                NM_SERVICE,
                profile.path.as_str(),
                NM_CONNECTION_INTERFACE,
            )
            .await
            .map_err(dbus_error)?;
            // One profile that cannot be deleted does not keep the others.
            if let Err(error) = proxy.call::<_, _, ()>("Delete", &()).await {
                result = Err(dbus_error(error));
            }
        }
        self.forget_profiles();
        result
    }

    async fn deactivate_wifi(&self) -> Result<(), BackendError> {
        let connection = self.connection().await?;
        self.activations().wifi = None;
        let device = self.device_path(connection, DEVICE_TYPE_WIFI, None).await?;
        let proxy = zbus::Proxy::new(connection, NM_SERVICE, device.as_str(), NM_DEVICE_INTERFACE)
            .await
            .map_err(dbus_error)?;
        proxy
            .call::<_, _, ()>("Disconnect", &())
            .await
            .map_err(dbus_error)
    }

    async fn set_wired_enabled(&self, interface: &str, enabled: bool) -> Result<(), BackendError> {
        let connection = self.connection().await?;
        let device = self
            .device_path(connection, DEVICE_TYPE_ETHERNET, Some(interface))
            .await?;

        let proxy = zbus::Proxy::new(connection, NM_SERVICE, device.as_str(), NM_DEVICE_INTERFACE)
            .await
            .map_err(dbus_error)?;

        if !enabled {
            match proxy.call::<_, _, ()>("Disconnect", &()).await {
                Ok(()) => {}
                // The device already has no active connection.
                Err(zbus::Error::MethodError(name, _, _))
                    if name.as_str().ends_with(".NotActive") => {}
                Err(error) => return Err(dbus_error(error)),
            }
            // Only a device that really went down reads as off.
            if let Ok(mut disabled) = self.disabled_wired.lock() {
                disabled.insert(interface.to_string());
            }
            return Ok(());
        }

        if let Ok(mut disabled) = self.disabled_wired.lock() {
            disabled.remove(interface);
        }

        let available: Vec<OwnedObjectPath> = proxy
            .get_property("AvailableConnections")
            .await
            .map_err(dbus_error)?;
        let Some(profile) = available.into_iter().next() else {
            // Enabled means no longer administratively disabled. Without a
            // saved profile there is nothing to activate, which is not an error.
            return Ok(());
        };
        self.activate_connection(connection, &profile, &device)
            .await
            .map(|_| ())
    }

    async fn activate_vpn(&self, uuid: &str) -> Result<(), BackendError> {
        let connection = self.connection().await?;
        let profiles = self.profiles(connection).await?;
        let Some(profile) = profiles
            .iter()
            .find(|profile| profile.uuid().as_deref() == Some(uuid))
        else {
            return Err(BackendError::Unavailable(format!(
                "VPN profile {uuid} was not found"
            )));
        };

        self.set_vpn_failure(uuid, None);
        let device = null_path();
        let error = match self
            .activate_connection(connection, &profile.path, &device)
            .await
        {
            Ok(active) => match self.activations().vpn_started(active, uuid) {
                Some(failure) => BackendError::Message(failure.reason),
                None => return Ok(()),
            },
            Err(error) => error,
        };
        self.set_vpn_failure(uuid, Some(error.to_string()));
        Err(error)
    }

    async fn deactivate_vpn(&self, uuid: &str) -> Result<(), BackendError> {
        let connection = self.connection().await?;
        let managed = self.managed_objects(connection).await?;
        let active = active_connections(&managed);
        let Some((path, _)) = active
            .iter()
            .find(|(_, active)| active.uuid.as_deref() == Some(uuid))
        else {
            return Ok(());
        };

        self.set_vpn_failure(uuid, None);
        // Stopping a VPN that is still coming up is not a failure.
        self.activations().vpns.remove(path);

        let proxy = zbus::Proxy::new(connection, NM_SERVICE, NM_PATH, NM_INTERFACE)
            .await
            .map_err(dbus_error)?;
        proxy
            .call::<_, _, ()>("DeactivateConnection", &(path,))
            .await
            .map_err(dbus_error)
    }

    async fn set_airplane_mode(&self, enabled: bool) -> Result<(), BackendError> {
        let connection = self.connection().await?;
        let values = self.nm_properties(connection).await?;
        let wireless_enabled = get_bool(&values, "WirelessEnabled").unwrap_or(false);
        let wwan_enabled = get_bool(&values, "WwanEnabled");

        if enabled {
            let radios = self.rfkill_radios();
            let blocked: Vec<RfkillDevice> =
                radios.iter().map(|(radio, _)| radio.clone()).collect();
            // Snapshot only from a live state. Turning airplane mode on twice,
            // or after it was turned on elsewhere, keeps the first snapshot;
            // one left over from a mode turned off elsewhere is replaced.
            if !airplane_enabled(&blocked, wireless_enabled, wwan_enabled) {
                if let Ok(mut saved) = self.airplane_saved.lock() {
                    *saved = Some(AirplaneSaved {
                        wireless_enabled,
                        wwan_enabled,
                        radios,
                    });
                }
            }

            self.set_nm_property(
                connection,
                NM_INTERFACE,
                "WirelessEnabled",
                Variant::from(false),
            )
            .await?;
            if wwan_enabled.is_some() {
                if let Err(error) = self
                    .set_nm_property(
                        connection,
                        NM_INTERFACE,
                        "WwanEnabled",
                        Variant::from(false),
                    )
                    .await
                {
                    tracing::debug!(%error, "disabling the mobile radio failed");
                }
            }

            for (name, error) in rfkill::set_wireless_soft_blocked_via(
                &self.rfkill_root,
                true,
                Path::new(rfkill::RFKILL_DEVICE),
            ) {
                tracing::debug!(radio = %name, %error, "blocking a radio for airplane mode failed");
            }
            return Ok(());
        }

        let saved = self
            .airplane_saved
            .lock()
            .ok()
            .and_then(|mut saved| saved.take());
        // Without a snapshot (the mode was turned on elsewhere, or before the
        // shell started) turning it off brings every radio back.
        let (wireless, wwan) = match &saved {
            Some(saved) => (saved.wireless_enabled, saved.wwan_enabled),
            None => (true, wwan_enabled.map(|_| true)),
        };

        // Unblock first: NetworkManager cannot enable a soft-blocked radio.
        match &saved {
            Some(saved) => {
                for (name, error) in rfkill::restore_soft_state_via(
                    &self.rfkill_root,
                    &saved.radios,
                    Path::new(rfkill::RFKILL_DEVICE),
                ) {
                    tracing::debug!(radio = %name, %error, "restoring a radio failed");
                }
            }
            None => {
                for (name, error) in rfkill::set_wireless_soft_blocked_via(
                    &self.rfkill_root,
                    false,
                    Path::new(rfkill::RFKILL_DEVICE),
                ) {
                    tracing::debug!(radio = %name, %error, "unblocking a radio failed");
                }
            }
        }

        self.set_nm_property(
            connection,
            NM_INTERFACE,
            "WirelessEnabled",
            Variant::from(wireless),
        )
        .await?;
        if let Some(wwan) = wwan {
            if let Err(error) = self
                .set_nm_property(connection, NM_INTERFACE, "WwanEnabled", Variant::from(wwan))
                .await
            {
                tracing::debug!(%error, "restoring the mobile radio failed");
            }
        }
        Ok(())
    }

    async fn watch(&self, events: Sender<NetworkBackendEvent>) -> Result<(), BackendError> {
        let connection = self.connection().await?;

        // Devices, access points, active connections and settings live under
        // the NetworkManager root.
        let rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .path_namespace(NM_PATH)
            .build()
            .map_err(dbus_error)?;
        let mut signals =
            zbus::MessageStream::for_match_rule(rule, connection, NonZeroUsize::new(64))
                .await
                .map_err(dbus_error)?;

        // The object manager sits above it, at `/org/freedesktop`, so its
        // InterfacesAdded and InterfacesRemoved need their own rule.
        let rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .path(NM_OBJECT_MANAGER_PATH)
            .interface(OBJECT_MANAGER_INTERFACE)
            .build()
            .map_err(dbus_error)?;
        let mut objects =
            zbus::MessageStream::for_match_rule(rule, connection, NonZeroUsize::new(64))
                .await
                .map_err(dbus_error)?;

        let dbus = zbus::Proxy::new(connection, DBUS_SERVICE, DBUS_PATH, DBUS_INTERFACE)
            .await
            .map_err(dbus_error)?;
        let mut owner_changed = dbus
            .receive_signal_with_args("NameOwnerChanged", &[(0, NM_SERVICE)])
            .await
            .map_err(dbus_error)?;

        loop {
            let event = tokio::select! {
                message = signals.next() => {
                    let Some(message) = message else {
                        break;
                    };
                    let Ok(message) = message else {
                        continue;
                    };
                    let header = message.header();
                    let (Some(member), Some(path)) = (header.member(), header.path()) else {
                        continue;
                    };
                    match member.as_str() {
                        "StateChanged" => {
                            let interface = header.interface().map(|name| name.as_str());
                            let failure = match interface {
                                Some(NM_DEVICE_INTERFACE) => {
                                    let Ok((state, _, reason)) =
                                        message.body().deserialize::<(u32, u32, u32)>()
                                    else {
                                        continue;
                                    };
                                    self.activations().device_changed(path.as_str(), state, reason)
                                }
                                Some(NM_ACTIVE_INTERFACE) => {
                                    let Ok((state, reason)) =
                                        message.body().deserialize::<(u32, u32)>()
                                    else {
                                        continue;
                                    };
                                    self.activations().active_changed(path.as_str(), state, reason)
                                }
                                _ => continue,
                            };
                            // The properties that moved with it report the rest.
                            let Some(failure) = failure else {
                                continue;
                            };
                            if let ActivationTarget::Vpn { uuid } = &failure.target {
                                self.set_vpn_failure(uuid, Some(failure.reason.clone()));
                            }
                            if events
                                .send(NetworkBackendEvent::ActivationFailed(failure))
                                .await
                                .is_err()
                            {
                                return Ok(());
                            }
                            continue;
                        }
                        "NewConnection" | "ConnectionRemoved" | "Updated" => {
                            self.forget_profiles();
                        }
                        "PropertiesChanged" => {
                            let Ok((interface, changed, _)) = message.body().deserialize::<(
                                String,
                                HashMap<String, OwnedVariant>,
                                Vec<String>,
                            )>() else {
                                continue;
                            };
                            let details = self.details.load(Ordering::Relaxed);
                            // Only a shown list has a scan to finish.
                            if details
                                && interface == NM_WIRELESS_INTERFACE
                                && changed.contains_key("LastScan")
                                && events.send(NetworkBackendEvent::ScanFinished).await.is_err()
                            {
                                return Ok(());
                            }
                            let active_ap = self.active_ap.lock().ok().and_then(|ap| ap.clone());
                            if unseen_change(
                                path.as_str(),
                                &interface,
                                changed.keys().map(String::as_str),
                                details,
                                active_ap.as_ref().map(|ap| ap.as_str()),
                            ) {
                                continue;
                            }
                        }
                        _ => continue,
                    }
                    NetworkBackendEvent::Changed
                }
                message = objects.next() => {
                    let Some(message) = message else {
                        break;
                    };
                    let Ok(message) = message else {
                        continue;
                    };
                    let Ok(path) = message
                        .body()
                        .deserialize_ignore_signature::<OwnedObjectPath>()
                    else {
                        continue;
                    };
                    // Other services may export objects at the same root.
                    if !path.as_str().starts_with(NM_PATH) {
                        continue;
                    }
                    NetworkBackendEvent::Changed
                }
                owner = owner_changed.next() => {
                    let Some(message) = owner else {
                        break;
                    };
                    let Ok((_, _, new_owner)) =
                        message.body().deserialize::<(String, String, String)>()
                    else {
                        continue;
                    };
                    self.forget_profiles();
                    *self.activations() = Activations::default();
                    if new_owner.is_empty() {
                        // NetworkManager stopped. The service reports the
                        // feature unavailable and probes until it returns.
                        return Err(BackendError::Unavailable(
                            "NetworkManager left the bus".to_string(),
                        ));
                    }
                    NetworkBackendEvent::Reconnected
                }
            };
            if events.send(event).await.is_err() {
                return Ok(());
            }
        }

        Err(BackendError::Unavailable(
            "the NetworkManager signal stream ended".to_string(),
        ))
    }
}

// `MessageStream` yields `Option<Message>` through `StreamExt`.
use futures_util::StreamExt;

struct WifiDevice {
    state: DeviceState,
    active_ap: Option<OwnedObjectPath>,
    access_points: Vec<OwnedObjectPath>,
}

struct AccessPointInfo {
    ssid: Option<String>,
    ssid_bytes: Option<Vec<u8>>,
    bssid: Option<String>,
    strength: u8,
    frequency: u32,
    bandwidth: u32,
    max_bitrate: u32,
    mode: WifiMode,
    flags: u32,
    wpa_flags: u32,
    rsn_flags: u32,
}

impl AccessPointInfo {
    fn into_model(self, security: SecurityType, saved: bool) -> AccessPointModel {
        AccessPointModel {
            bssid: self.bssid,
            strength: self.strength,
            frequency: self.frequency,
            bandwidth: self.bandwidth,
            max_bitrate: self.max_bitrate,
            has_saved_profile: saved,
            ..AccessPointModel::new(
                self.ssid_bytes.as_deref().unwrap_or_default(),
                self.mode,
                security,
            )
        }
    }
}

/// Whether a `PropertiesChanged` signal only touches what the model leaves
/// out while the access point list is hidden: another access point's
/// strength, or the device's list of access points. Signal strength changes
/// all the time, and each change would cost a full read.
fn unseen_change<'a>(
    path: &str,
    interface: &str,
    mut changed: impl Iterator<Item = &'a str>,
    details: bool,
    active_ap: Option<&str>,
) -> bool {
    if details {
        return false;
    }
    if interface == NM_AP_INTERFACE {
        return Some(path) != active_ap;
    }
    if interface == NM_WIRELESS_INTERFACE {
        return changed.all(|name| matches!(name, "AccessPoints" | "LastScan"));
    }
    false
}

/// Whether the machine is in airplane mode, read from the radios themselves
/// so a change made elsewhere (rfkill, nmcli, a hardware key, a restart of the
/// shell) shows up.
///
/// With rfkill radios, airplane mode means every one of them is blocked. A
/// machine without rfkill falls back to NetworkManager's Wi-Fi and mobile
/// switches.
fn airplane_enabled(
    radios: &[RfkillDevice],
    wireless_enabled: bool,
    wwan_enabled: Option<bool>,
) -> bool {
    let radios: Vec<&RfkillDevice> = radios
        .iter()
        .filter(|radio| radio.kind.is_wireless())
        .collect();
    if radios.is_empty() {
        return !wireless_enabled && wwan_enabled != Some(true);
    }
    radios
        .iter()
        .all(|radio| radio.soft_blocked || radio.hard_blocked)
}

/// The Wi-Fi device the shell shows and controls when several exist: an
/// activated one first, then the lowest interface name. `GetManagedObjects`
/// returns a map, so its order cannot decide.
fn pick_wifi_device(managed: &ManagedObjects) -> Option<&OwnedObjectPath> {
    managed
        .iter()
        .filter_map(|(path, interfaces)| {
            let device = interfaces.get(NM_DEVICE_INTERFACE)?;
            if get_u32(device, "DeviceType") != Some(DEVICE_TYPE_WIFI) {
                return None;
            }
            let state = DeviceState::from_u32(get_u32(device, "State").unwrap_or(0));
            let interface = get_string(device, "Interface").unwrap_or_default();
            Some(((!state.is_active(), interface, path.as_str()), path))
        })
        .min_by(|left, right| left.0.cmp(&right.0))
        .map(|(_, path)| path)
}

fn access_point(managed: &ManagedObjects, path: &OwnedObjectPath) -> Option<AccessPointInfo> {
    let ap = managed.get(path)?.get(NM_AP_INTERFACE)?;
    let ssid_bytes = get_bytes(ap, "Ssid");
    let ssid = ssid_bytes
        .as_deref()
        .map(ssid_to_utf8)
        .filter(|ssid| !ssid.is_empty());
    Some(AccessPointInfo {
        ssid,
        ssid_bytes,
        bssid: get_string(ap, "Bssid").or_else(|| get_string(ap, "HwAddress")),
        strength: get_u8(ap, "Strength").unwrap_or(0),
        frequency: get_u32(ap, "Frequency").unwrap_or(0),
        bandwidth: get_u32(ap, "Bandwidth").unwrap_or(0),
        max_bitrate: get_u32(ap, "MaxBitrate").unwrap_or(0),
        mode: WifiMode::from_u32(get_u32(ap, "Mode").unwrap_or(2)),
        flags: get_u32(ap, "Flags").unwrap_or(0),
        wpa_flags: get_u32(ap, "WpaFlags").unwrap_or(0),
        rsn_flags: get_u32(ap, "RsnFlags").unwrap_or(0),
    })
}

fn access_point_security(managed: &ManagedObjects, ssid: &[u8]) -> Option<SecurityType> {
    let mut best: Option<AccessPointInfo> = None;
    for interfaces in managed.values() {
        let Some(ap) = interfaces.get(NM_AP_INTERFACE) else {
            continue;
        };
        let Some(ssid_bytes) = get_bytes(ap, "Ssid") else {
            continue;
        };
        if ssid_bytes != ssid {
            continue;
        }
        let strength = get_u8(ap, "Strength").unwrap_or(0);
        if best
            .as_ref()
            .map(|best| strength > best.strength)
            .unwrap_or(true)
        {
            best = Some(AccessPointInfo {
                ssid: None,
                ssid_bytes: None,
                bssid: None,
                strength,
                frequency: 0,
                bandwidth: 0,
                max_bitrate: 0,
                mode: WifiMode::Infrastructure,
                flags: get_u32(ap, "Flags").unwrap_or(0),
                wpa_flags: get_u32(ap, "WpaFlags").unwrap_or(0),
                rsn_flags: get_u32(ap, "RsnFlags").unwrap_or(0),
            });
        }
    }
    best.map(|info| security_from_flags(info.flags, info.wpa_flags, info.rsn_flags))
}

fn active_connections(managed: &ManagedObjects) -> HashMap<OwnedObjectPath, ActiveConnection> {
    managed
        .iter()
        .filter_map(|(path, interfaces)| {
            let active = interfaces.get(NM_ACTIVE_INTERFACE)?;
            Some((
                path.clone(),
                ActiveConnection {
                    uuid: get_string(active, "Uuid"),
                    id: get_string(active, "Id"),
                    kind: get_string(active, "Type"),
                    vpn: get_bool(active, "Vpn").unwrap_or(false),
                    external: get_u32(active, "StateFlags")
                        .map(|flags| flags & ACTIVE_CONNECTION_EXTERNAL != 0)
                        .unwrap_or(false),
                },
            ))
        })
        .collect()
}

fn vpn_model(
    profiles: &[ConnectionProfile],
    active: &HashMap<OwnedObjectPath, ActiveConnection>,
    failures: &Mutex<HashMap<String, String>>,
) -> VpnModel {
    let active_vpns: Vec<&ActiveConnection> = active
        .values()
        .filter(|active| {
            active.vpn || matches!(active.kind.as_deref(), Some("vpn") | Some("wireguard"))
        })
        .collect();
    let failures = failures.lock().ok();

    let profiles: Vec<VpnProfileModel> = profiles
        .iter()
        .filter_map(|profile| {
            let kind = VpnKind::parse(&profile.kind()?)?;
            let uuid = profile.uuid()?;
            let name = profile.id().unwrap_or_else(|| uuid.clone());
            let is_active = active_vpns
                .iter()
                .find(|active| active.uuid.as_deref() == Some(uuid.as_str()));
            let external = is_active.map(|active| active.external).unwrap_or(false);
            // A tunnel that came up since, from anywhere, has not failed.
            let activation_failed = failures
                .as_ref()
                .filter(|_| is_active.is_none())
                .and_then(|failures| failures.get(&uuid).cloned());
            Some(VpnProfileModel {
                uuid,
                name,
                kind,
                active: is_active.is_some(),
                external,
                icon_name: "network-vpn-symbolic".to_string(),
                activation_failed,
            })
        })
        .collect();

    VpnModel {
        available: !profiles.is_empty(),
        profiles,
    }
}

fn ip4_address(managed: &ManagedObjects, device: &HashMap<String, OwnedVariant>) -> Option<String> {
    let config = get_object(device, "Ip4Config")?;
    let config = managed.get(&config)?.get(NM_IP4_INTERFACE)?;

    if let Some(data) = config.get("AddressData") {
        if let Ok(entries) = Vec::<HashMap<String, OwnedVariant>>::try_from(data.clone()) {
            if let Some(address) = entries
                .first()
                .and_then(|entry| get_string(entry, "address"))
            {
                return Some(address);
            }
        }
    }

    let addresses = config
        .get("Addresses")
        .and_then(|value| Vec::<Vec<u32>>::try_from(value.clone()).ok())?;
    let address = addresses.first()?.first()?;
    // The legacy `Addresses` property stores the address in network byte order.
    Some(Ipv4Addr::from(u32::from_be(*address)).to_string())
}

fn wifi_settings(
    ssid: &[u8],
    security: SecurityType,
    password: Option<&str>,
) -> Result<SettingsMap, BackendError> {
    let mut settings: SettingsMap = HashMap::new();
    settings.insert(
        "connection".to_string(),
        HashMap::from([
            ("id".to_string(), value(ssid_to_utf8(ssid))),
            ("type".to_string(), value("802-11-wireless")),
            ("uuid".to_string(), value(generate_uuid())),
        ]),
    );
    settings.insert(
        "802-11-wireless".to_string(),
        HashMap::from([
            ("ssid".to_string(), value(ssid.to_vec())),
            ("mode".to_string(), value("infrastructure")),
        ]),
    );
    settings.insert(
        "ipv4".to_string(),
        HashMap::from([("method".to_string(), value("auto"))]),
    );
    settings.insert(
        "ipv6".to_string(),
        HashMap::from([("method".to_string(), value("auto"))]),
    );

    if let Some(section) = wireless_security(security, password)? {
        settings.insert("802-11-wireless-security".to_string(), section);
    }

    Ok(settings)
}

fn set_wifi_security(
    settings: &mut SettingsMap,
    security: SecurityType,
    password: &str,
) -> Result<(), BackendError> {
    match wireless_security(security, Some(password))? {
        Some(section) => {
            settings.insert("802-11-wireless-security".to_string(), section);
        }
        // An open network has no security section. An empty one is invalid.
        None => {
            settings.remove("802-11-wireless-security");
        }
    }
    Ok(())
}

/// The `802-11-wireless-security` section for a security type, or `None` for
/// an open network.
fn wireless_security(
    security: SecurityType,
    password: Option<&str>,
) -> Result<Option<HashMap<String, OwnedVariant>>, BackendError> {
    let password = || {
        password
            .map(str::to_string)
            .ok_or_else(|| missing_password(security))
    };
    let section = match security {
        SecurityType::None | SecurityType::Unknown => return Ok(None),
        SecurityType::Owe => HashMap::from([("key-mgmt".to_string(), value("owe"))]),
        SecurityType::StaticWep | SecurityType::DynamicWep => HashMap::from([
            ("key-mgmt".to_string(), value("none")),
            // NM_WEP_KEY_TYPE_PASSPHRASE
            ("wep-key-type".to_string(), value(1u32)),
            ("wep-key0".to_string(), value(password()?)),
        ]),
        SecurityType::WpaPsk | SecurityType::Wpa2Psk => HashMap::from([
            ("key-mgmt".to_string(), value("wpa-psk")),
            ("psk".to_string(), value(password()?)),
        ]),
        SecurityType::Wpa3Sae => HashMap::from([
            ("key-mgmt".to_string(), value("sae")),
            ("psk".to_string(), value(password()?)),
        ]),
        SecurityType::Wpa2Enterprise
        | SecurityType::WpaEnterprise
        | SecurityType::Wpa3SuiteB192
        | SecurityType::Leap => {
            return Err(BackendError::Unsupported {
                backend: "networkmanager",
                capability: "creating an 802.1X profile from a password",
            });
        }
    };
    Ok(Some(section))
}

fn missing_password(security: SecurityType) -> BackendError {
    BackendError::Message(format!("{} network needs a password", security.label()))
}

/// Find a wireless profile for this SSID. Checking the kind and the SSID in one
/// predicate matters: the first wireless profile may belong to another network.
fn find_wireless_profile<'a>(
    profiles: &'a [ConnectionProfile],
    ssid: &'a [u8],
) -> Option<&'a ConnectionProfile> {
    wireless_profiles(profiles, ssid).next()
}

fn wireless_profiles<'a>(
    profiles: &'a [ConnectionProfile],
    ssid: &'a [u8],
) -> impl Iterator<Item = &'a ConnectionProfile> {
    profiles.iter().filter(move |profile| {
        profile.kind().as_deref() == Some("802-11-wireless")
            && profile.ssid().as_deref() == Some(ssid)
    })
}

fn null_path() -> OwnedObjectPath {
    OwnedObjectPath::try_from("/").expect("the root object path is valid")
}

fn dbus_error(error: zbus::Error) -> BackendError {
    BackendError::Unavailable(error.to_string())
}

fn value<T: Into<Variant<'static>>>(value: T) -> OwnedVariant {
    OwnedVariant::try_from(value.into()).expect("a plain value converts to OwnedVariant")
}

fn get_value<'a>(map: &'a HashMap<String, OwnedVariant>, key: &str) -> Option<&'a OwnedVariant> {
    map.get(key)
}

fn get_string(map: &HashMap<String, OwnedVariant>, key: &str) -> Option<String> {
    get_value(map, key).and_then(|value| String::try_from(value.clone()).ok())
}

fn get_u32(map: &HashMap<String, OwnedVariant>, key: &str) -> Option<u32> {
    get_value(map, key).and_then(|value| u32::try_from(value.clone()).ok())
}

fn get_u8(map: &HashMap<String, OwnedVariant>, key: &str) -> Option<u8> {
    get_value(map, key).and_then(|value| u8::try_from(value.clone()).ok())
}

fn get_bool(map: &HashMap<String, OwnedVariant>, key: &str) -> Option<bool> {
    get_value(map, key).and_then(|value| bool::try_from(value.clone()).ok())
}

fn get_object(map: &HashMap<String, OwnedVariant>, key: &str) -> Option<OwnedObjectPath> {
    get_value(map, key).and_then(|value| OwnedObjectPath::try_from(value.clone()).ok())
}

fn get_objects(map: &HashMap<String, OwnedVariant>, key: &str) -> Option<Vec<OwnedObjectPath>> {
    get_value(map, key).and_then(|value| Vec::<OwnedObjectPath>::try_from(value.clone()).ok())
}

fn get_bytes(map: &HashMap<String, OwnedVariant>, key: &str) -> Option<Vec<u8>> {
    get_value(map, key).and_then(|value| Vec::<u8>::try_from(value.clone()).ok())
}

/// A UUID v4 shaped string. NetworkManager only requires uniqueness.
fn generate_uuid() -> String {
    let mut bytes = [0u8; 16];
    let filled = File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .is_ok();
    if !filled {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id() as u128;
        bytes = (nanos ^ (pid << 64)).to_le_bytes();
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(id: &str, ssid: &[u8]) -> ConnectionProfile {
        let mut settings = SettingsMap::new();
        settings.insert(
            "connection".to_string(),
            HashMap::from([
                ("id".to_string(), value(id.to_string())),
                ("type".to_string(), value("802-11-wireless")),
            ]),
        );
        settings.insert(
            "802-11-wireless".to_string(),
            HashMap::from([("ssid".to_string(), value(ssid.to_vec()))]),
        );
        ConnectionProfile {
            path: OwnedObjectPath::try_from(format!(
                "/org/freedesktop/NetworkManager/Settings/{id}"
            ))
            .unwrap(),
            settings,
        }
    }

    #[test]
    fn a_profile_is_found_past_another_wireless_profile() {
        let profiles = [profile("1", b"home"), profile("2", b"cafe")];
        assert_eq!(
            find_wireless_profile(&profiles, b"cafe").unwrap().id(),
            Some("2".to_string())
        );
        assert!(find_wireless_profile(&profiles, b"office").is_none());
    }

    fn radio(kind: rfkill::RfkillKind, soft_blocked: bool) -> RfkillDevice {
        RfkillDevice {
            index: 0,
            name: kind.label().to_string(),
            kind,
            soft_blocked,
            hard_blocked: false,
        }
    }

    #[test]
    fn hidden_access_points_do_not_wake_the_service() {
        let ap = "/org/freedesktop/NetworkManager/AccessPoint/7";
        let active_path = "/org/freedesktop/NetworkManager/AccessPoint/1";
        let active = Some(active_path);
        let device = "/org/freedesktop/NetworkManager/Devices/2";

        assert!(unseen_change(
            ap,
            NM_AP_INTERFACE,
            ["Strength"].into_iter(),
            false,
            active
        ));
        // The active one drives the bar icon.
        assert!(!unseen_change(
            active_path,
            NM_AP_INTERFACE,
            ["Strength"].into_iter(),
            false,
            active
        ));
        // With the dropdown open every access point counts.
        assert!(!unseen_change(
            ap,
            NM_AP_INTERFACE,
            ["Strength"].into_iter(),
            true,
            active
        ));

        assert!(unseen_change(
            device,
            NM_WIRELESS_INTERFACE,
            ["AccessPoints", "LastScan"].into_iter(),
            false,
            active
        ));
        assert!(!unseen_change(
            device,
            NM_WIRELESS_INTERFACE,
            ["ActiveAccessPoint", "AccessPoints"].into_iter(),
            false,
            active
        ));
        assert!(!unseen_change(
            device,
            NM_DEVICE_INTERFACE,
            ["State"].into_iter(),
            false,
            active
        ));
    }

    #[test]
    fn airplane_mode_is_read_from_the_radios() {
        use rfkill::RfkillKind::{Bluetooth, Wlan};

        assert!(airplane_enabled(
            &[radio(Wlan, true), radio(Bluetooth, true)],
            true,
            None
        ));
        // Wi-Fi off alone is not airplane mode while Bluetooth is on.
        assert!(!airplane_enabled(
            &[radio(Wlan, true), radio(Bluetooth, false)],
            false,
            None
        ));
        // Without rfkill, NetworkManager's switches decide.
        assert!(airplane_enabled(&[], false, None));
        assert!(airplane_enabled(&[], false, Some(false)));
        assert!(!airplane_enabled(&[], false, Some(true)));
        assert!(!airplane_enabled(&[], true, None));
    }

    fn wifi_device(path: &str, interface: &str, state: u32) -> (OwnedObjectPath, Interfaces) {
        let device = HashMap::from([
            ("DeviceType".to_string(), value(DEVICE_TYPE_WIFI)),
            ("Interface".to_string(), value(interface.to_string())),
            ("State".to_string(), value(state)),
        ]);
        (
            OwnedObjectPath::try_from(path.to_string()).unwrap(),
            HashMap::from([(NM_DEVICE_INTERFACE.to_string(), device)]),
        )
    }

    #[test]
    fn the_wifi_device_is_the_active_one_then_the_first_by_name() {
        let mut managed: ManagedObjects = HashMap::from([
            wifi_device("/org/freedesktop/NetworkManager/Devices/3", "wlan1", 30),
            wifi_device("/org/freedesktop/NetworkManager/Devices/2", "wlan0", 30),
        ]);
        assert_eq!(
            pick_wifi_device(&managed).unwrap().as_str(),
            "/org/freedesktop/NetworkManager/Devices/2"
        );

        let (path, interfaces) =
            wifi_device("/org/freedesktop/NetworkManager/Devices/3", "wlan1", 100);
        managed.insert(path, interfaces);
        assert_eq!(
            pick_wifi_device(&managed).unwrap().as_str(),
            "/org/freedesktop/NetworkManager/Devices/3"
        );
    }

    #[test]
    fn a_wifi_failure_is_reported_once_for_the_network_we_started() {
        let device =
            OwnedObjectPath::try_from("/org/freedesktop/NetworkManager/Devices/2").unwrap();
        let mut activations = Activations {
            wifi: Some((device.clone(), b"home".to_vec())),
            ..Activations::default()
        };

        // Another device, then the steps on the way up.
        assert!(activations
            .device_changed("/org/freedesktop/NetworkManager/Devices/3", 120, 7)
            .is_none());
        assert!(activations
            .device_changed(device.as_str(), 30, 60)
            .is_none());
        assert!(activations.device_changed(device.as_str(), 60, 0).is_none());
        assert_eq!(
            activations.device_changed(device.as_str(), 120, 7),
            Some(ActivationFailure::wifi(b"home".to_vec(), 7))
        );
        // NetworkManager may retry by itself.
        assert!(activations
            .device_changed(device.as_str(), 120, 7)
            .is_none());

        activations.wifi = Some((device.clone(), b"home".to_vec()));
        assert!(activations
            .device_changed(device.as_str(), 100, 0)
            .is_none());
        assert!(activations
            .device_changed(device.as_str(), 120, 8)
            .is_none());
    }

    #[test]
    fn a_vpn_failure_is_reported_even_before_the_reply() {
        let path = |id: u32| {
            OwnedObjectPath::try_from(format!(
                "/org/freedesktop/NetworkManager/ActiveConnection/{id}"
            ))
            .unwrap()
        };
        let mut activations = Activations::default();

        assert!(activations.vpn_started(path(1), "work").is_none());
        assert!(activations.active_changed(path(1).as_str(), 1, 0).is_none());
        assert_eq!(
            activations.active_changed(path(1).as_str(), 4, 10),
            ActivationFailure::vpn("work".to_string(), 10)
        );

        // The signal was handled before the reply.
        assert!(activations.active_changed(path(2).as_str(), 4, 9).is_none());
        assert_eq!(
            activations.vpn_started(path(2), "work"),
            ActivationFailure::vpn("work".to_string(), 9)
        );

        // Once it is up, going down is not a failed activation.
        assert!(activations.vpn_started(path(3), "work").is_none());
        assert!(activations.active_changed(path(3).as_str(), 2, 1).is_none());
        assert!(activations.active_changed(path(3).as_str(), 4, 3).is_none());
    }

    #[test]
    fn an_open_network_writes_no_security_section() {
        let settings = wifi_settings(b"cafe", SecurityType::None, None).unwrap();
        assert!(!settings.contains_key("802-11-wireless-security"));

        let mut settings = wifi_settings(b"home", SecurityType::Wpa2Psk, Some("secret")).unwrap();
        set_wifi_security(&mut settings, SecurityType::None, "").unwrap();
        assert!(!settings.contains_key("802-11-wireless-security"));
    }

    #[test]
    fn a_password_network_writes_its_key_management() {
        let settings = wifi_settings(b"home", SecurityType::Wpa2Psk, Some("secret")).unwrap();
        let section = &settings["802-11-wireless-security"];
        assert_eq!(get_string(section, "key-mgmt").as_deref(), Some("wpa-psk"));
        assert_eq!(get_string(section, "psk").as_deref(), Some("secret"));

        assert!(wifi_settings(b"home", SecurityType::Wpa3Sae, None).is_err());
        assert!(wifi_settings(b"corp", SecurityType::Wpa2Enterprise, Some("x")).is_err());
    }
}
