//! The kdeconnectd backend, on the session bus.
//!
//! The daemon is D-Bus activatable, so any call to it starts it. The backend
//! asks the bus whether it runs and calls it only after that, or when the
//! user asks to start it.
//!
//! kdeconnectd has no object manager and sends no `PropertiesChanged`. The
//! watch listens to its own signals on the daemon, device, battery and mobile
//! network interfaces, so notification, media and SMS traffic never wakes
//! the shell. Battery and network reports carry their values and need no read.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use async_channel::Sender;
use async_trait::async_trait;
use futures_util::stream::select_all;
use futures_util::StreamExt;
use tokio::sync::OnceCell;
use zbus::message::Type;
use zbus::proxy::SignalStream;
use zbus::wire::DynamicDeserialize;
use zbus::{DynamicType, MatchRule, Message, MessageStream, OwnedVariant};

use crate::error::BackendError;
use crate::kdeconnect::backend::{KdeConnectBackend, KdeConnectBackendEvent, Presence};
use crate::kdeconnect::model::{
    sort_devices, Cellular, DaemonState, DeviceBattery, DeviceKind, KdeConnectDevice,
    KdeConnectModel, LinkKind, PairState, Plugin,
};

const SERVICE: &str = "org.kde.kdeconnect";
const DAEMON_PATH: &str = "/modules/kdeconnect";
const DEVICES_PATH: &str = "/modules/kdeconnect/devices/";
const DAEMON_INTERFACE: &str = "org.kde.kdeconnect.daemon";
const DEVICE_INTERFACE: &str = "org.kde.kdeconnect.device";
const BATTERY_INTERFACE: &str = "org.kde.kdeconnect.device.battery";
const CELLULAR_INTERFACE: &str = "org.kde.kdeconnect.device.connectivity_report";
const FIND_INTERFACE: &str = "org.kde.kdeconnect.device.findmyphone";
const CLIPBOARD_INTERFACE: &str = "org.kde.kdeconnect.device.clipboard";
const SFTP_INTERFACE: &str = "org.kde.kdeconnect.device.sftp";
const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";
const DBUS_SERVICE: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";

const BATTERY_PLUGIN: &str = "kdeconnect_battery";
const CELLULAR_PLUGIN: &str = "kdeconnect_connectivity_report";
const FIND_PLUGIN: &str = "kdeconnect_findmyphone";
const CLIPBOARD_PLUGIN: &str = "kdeconnect_clipboard";
const SFTP_PLUGIN: &str = "kdeconnect_sftp";

const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// The daemon gives up on a mount after ten seconds.
const MOUNT_TIMEOUT: Duration = Duration::from_secs(30);
/// The daemon loads its plugins and certificates before it takes its name.
const START_TIMEOUT: Duration = Duration::from_secs(30);

const NOT_CONNECTED: &str = "The device is not connected";
const NO_ANSWER: &str = "KDE Connect did not answer";

type Properties = HashMap<String, OwnedVariant>;

#[derive(Default)]
pub struct KdeConnectDbusBackend {
    connection: OnceCell<zbus::Connection>,
    /// Whether the last read asked for nearby devices.
    nearby: AtomicBool,
    /// The devices the last read returned. Without nearby devices, signals
    /// about the others cannot change the model.
    shown: Mutex<HashSet<String>>,
}

impl KdeConnectDbusBackend {
    pub fn new() -> Self {
        Self::default()
    }

    async fn connection(&self) -> Result<&zbus::Connection, BackendError> {
        self.connection
            .get_or_try_init(zbus::Connection::session)
            .await
            .map_err(dbus_error)
    }

    /// Calls the daemon. The caller makes sure it runs.
    async fn call<B, R>(
        &self,
        path: &str,
        interface: &str,
        method: &str,
        body: &B,
        limit: Duration,
    ) -> Result<R, BackendError>
    where
        B: serde::Serialize + DynamicType + Sync,
        R: for<'d> DynamicDeserialize<'d>,
    {
        let connection = self.connection().await?;
        let call = connection.call_method(Some(SERVICE), path, Some(interface), method, body);
        let reply = timed(limit, call).await?.map_err(call_error)?;
        reply.body().deserialize().map_err(dbus_error)
    }

    async fn call_unit(
        &self,
        path: &str,
        interface: &str,
        method: &str,
        body: &(impl serde::Serialize + DynamicType + Sync),
    ) -> Result<(), BackendError> {
        let connection = self.connection().await?;
        let call = connection.call_method(Some(SERVICE), path, Some(interface), method, body);
        timed(CALL_TIMEOUT, call).await?.map_err(call_error)?;
        Ok(())
    }

    async fn properties(&self, path: &str, interface: &str) -> Result<Properties, BackendError> {
        self.call(
            path,
            PROPERTIES_INTERFACE,
            "GetAll",
            &(interface,),
            CALL_TIMEOUT,
        )
        .await
    }

    async fn bus_call<B, R>(
        &self,
        method: &str,
        body: &B,
        limit: Duration,
    ) -> Result<R, BackendError>
    where
        B: serde::Serialize + DynamicType + Sync,
        R: for<'d> DynamicDeserialize<'d>,
    {
        let connection = self.connection().await?;
        let call = connection.call_method(
            Some(DBUS_SERVICE),
            DBUS_PATH,
            Some(DBUS_SERVICE),
            method,
            body,
        );
        let reply = timed(limit, call).await?.map_err(dbus_error)?;
        reply.body().deserialize().map_err(dbus_error)
    }

    async fn name_owner_changes(
        &self,
    ) -> Result<(zbus::Proxy<'_>, SignalStream<'_>), BackendError> {
        let connection = self.connection().await?;
        let dbus = zbus::Proxy::new(connection, DBUS_SERVICE, DBUS_PATH, DBUS_SERVICE)
            .await
            .map_err(dbus_error)?;
        let changes = dbus
            .receive_signal_with_args("NameOwnerChanged", &[(0, SERVICE)])
            .await
            .map_err(dbus_error)?;
        Ok((dbus, changes))
    }

    async fn device_ids(&self, nearby: bool) -> Result<Vec<String>, BackendError> {
        // Arguments: only reachable, only paired.
        let mut ids: Vec<String> = self
            .call(
                DAEMON_PATH,
                DAEMON_INTERFACE,
                "devices",
                &(false, !nearby),
                CALL_TIMEOUT,
            )
            .await?;
        if !nearby {
            let requests: OwnedVariant = self
                .call(
                    DAEMON_PATH,
                    PROPERTIES_INTERFACE,
                    "Get",
                    &(DAEMON_INTERFACE, "pairingRequests"),
                    CALL_TIMEOUT,
                )
                .await?;
            for id in Vec::<String>::try_from(requests).unwrap_or_default() {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        Ok(ids)
    }

    /// `None` when the device went away during the read.
    async fn device(&self, id: &str) -> Result<Option<KdeConnectDevice>, BackendError> {
        let path = device_path(id);
        let properties = match self.properties(&path, DEVICE_INTERFACE).await {
            Ok(properties) => properties,
            Err(error) if is_gone(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut device = device_from_properties(id, &properties);
        if !device.is_connected() {
            return Ok(Some(device));
        }

        let loaded: Vec<String> = match self
            .call(&path, DEVICE_INTERFACE, "loadedPlugins", &(), CALL_TIMEOUT)
            .await
        {
            Ok(loaded) => loaded,
            Err(error) if is_gone(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        let supported = get_strings(&properties, "supportedPlugins");
        let reports = apply_plugins(&mut device, &loaded, &supported);

        if reports.battery {
            device.battery = self
                .plugin_properties(&path, "battery", BATTERY_INTERFACE)
                .await?
                .and_then(|battery| battery_from_properties(&battery));
        }
        if reports.cellular {
            device.cellular = self
                .plugin_properties(&path, "connectivity_report", CELLULAR_INTERFACE)
                .await?
                .and_then(|cellular| cellular_from_properties(&cellular));
        }
        Ok(Some(device))
    }

    /// `None` when the plugin unloaded during the read.
    async fn plugin_properties(
        &self,
        device: &str,
        plugin: &str,
        interface: &str,
    ) -> Result<Option<Properties>, BackendError> {
        match self
            .properties(&format!("{device}/{plugin}"), interface)
            .await
        {
            Ok(properties) => Ok(Some(properties)),
            Err(error) if is_gone(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    async fn device_call(&self, device: &str, method: &str) -> Result<(), BackendError> {
        self.call_unit(&device_path(device), DEVICE_INTERFACE, method, &())
            .await
            .map_err(not_connected)
    }

    async fn plugin_call(
        &self,
        device: &str,
        plugin: &str,
        interface: &str,
        method: &str,
    ) -> Result<(), BackendError> {
        let path = format!("{}/{plugin}", device_path(device));
        self.call_unit(&path, interface, method, &())
            .await
            .map_err(not_connected)
    }

    fn event_for(&self, signal: &Message) -> Option<KdeConnectBackendEvent> {
        let nearby = self.nearby.load(Ordering::Relaxed);
        let shown = self.shown.lock().unwrap_or_else(PoisonError::into_inner);
        classify(signal, nearby, &shown)
    }
}

#[async_trait]
impl KdeConnectBackend for KdeConnectDbusBackend {
    fn name(&self) -> &'static str {
        "kdeconnectd"
    }

    async fn presence(&self) -> Result<Presence, BackendError> {
        let running: bool = self
            .bus_call("NameHasOwner", &(SERVICE,), CALL_TIMEOUT)
            .await?;
        if running {
            return Ok(Presence::Running);
        }
        let activatable: Vec<String> = self
            .bus_call("ListActivatableNames", &(), CALL_TIMEOUT)
            .await?;
        Ok(if activatable.iter().any(|name| name == SERVICE) {
            Presence::Installed
        } else {
            Presence::Missing
        })
    }

    async fn wait_running(&self) -> Result<(), BackendError> {
        let (_dbus, mut changes) = self.name_owner_changes().await?;
        // Subscribed first, so a start in between is not missed.
        if self.presence().await? == Presence::Running {
            return Ok(());
        }
        loop {
            let change = changes.next().await.ok_or_else(bus_closed)?;
            if has_new_owner(&change) {
                return Ok(());
            }
        }
    }

    async fn reload(&self) -> Result<(), BackendError> {
        self.bus_call("ReloadConfig", &(), CALL_TIMEOUT).await
    }

    async fn start(&self) -> Result<(), BackendError> {
        let started: Result<u32, BackendError> = self
            .bus_call("StartServiceByName", &(SERVICE, 0u32), START_TIMEOUT)
            .await;
        if let Err(error) = started {
            tracing::warn!(
                %error,
                "starting kdeconnectd failed; it needs WAYLAND_DISPLAY in the D-Bus \
                 activation environment (dbus-update-activation-environment)"
            );
            return Err(message("KDE Connect did not start"));
        }
        Ok(())
    }

    async fn read(&self, nearby: bool) -> Result<KdeConnectModel, BackendError> {
        self.nearby.store(nearby, Ordering::Relaxed);
        let mut devices = Vec::new();
        for id in self.device_ids(nearby).await? {
            if let Some(device) = self.device(&id).await? {
                devices.push(device);
            }
        }
        sort_devices(&mut devices);
        *self.shown.lock().unwrap_or_else(PoisonError::into_inner) =
            devices.iter().map(|device| device.id.clone()).collect();
        Ok(KdeConnectModel {
            daemon: DaemonState::Running,
            devices,
        })
    }

    async fn discover(&self) -> Result<(), BackendError> {
        self.call_unit(DAEMON_PATH, DAEMON_INTERFACE, "forceOnNetworkChange", &())
            .await
    }

    async fn request_pairing(&self, device: &str) -> Result<(), BackendError> {
        self.device_call(device, "requestPairing").await
    }

    async fn accept_pairing(&self, device: &str) -> Result<(), BackendError> {
        self.device_call(device, "acceptPairing").await
    }

    async fn cancel_pairing(&self, device: &str) -> Result<(), BackendError> {
        self.device_call(device, "cancelPairing").await
    }

    async fn unpair(&self, device: &str) -> Result<(), BackendError> {
        self.device_call(device, "unpair").await
    }

    async fn ring(&self, device: &str) -> Result<(), BackendError> {
        self.plugin_call(device, "findmyphone", FIND_INTERFACE, "ring")
            .await
    }

    async fn send_clipboard(&self, device: &str) -> Result<(), BackendError> {
        self.plugin_call(device, "clipboard", CLIPBOARD_INTERFACE, "sendClipboard")
            .await
    }

    async fn mount(&self, device: &str) -> Result<String, BackendError> {
        let path = format!("{}/sftp", device_path(device));
        let mounted: bool = self
            .call(&path, SFTP_INTERFACE, "mountAndWait", &(), MOUNT_TIMEOUT)
            .await
            .map_err(not_connected)?;
        if !mounted {
            let error: String = self
                .call(&path, SFTP_INTERFACE, "getMountError", &(), CALL_TIMEOUT)
                .await
                .unwrap_or_default();
            tracing::warn!(%error, "mounting the files of a device failed");
            return Err(message(if error.is_empty() {
                "The files could not be opened"
            } else {
                error.as_str()
            }));
        }
        self.call(&path, SFTP_INTERFACE, "mountPoint", &(), CALL_TIMEOUT)
            .await
    }

    async fn set_plugin(
        &self,
        device: &str,
        plugin: Plugin,
        enabled: bool,
    ) -> Result<(), BackendError> {
        self.call_unit(
            &device_path(device),
            DEVICE_INTERFACE,
            "setPluginEnabled",
            &(plugin.id(), enabled),
        )
        .await
        .map_err(not_connected)
    }

    async fn watch(&self, events: Sender<KdeConnectBackendEvent>) -> Result<(), BackendError> {
        let connection = self.connection().await?;
        let mut streams = Vec::new();
        for rule in match_rules().map_err(dbus_error)? {
            let stream = MessageStream::for_match_rule(rule, connection, NonZeroUsize::new(64))
                .await
                .map_err(dbus_error)?;
            streams.push(stream);
        }
        let mut signals = select_all(streams);
        let (_dbus, mut owner_changes) = self.name_owner_changes().await?;

        if events.send(KdeConnectBackendEvent::Ready).await.is_err() {
            return Ok(());
        }
        loop {
            tokio::select! {
                signal = signals.next() => {
                    let signal = signal.ok_or_else(bus_closed)?;
                    let event = signal.ok().and_then(|signal| self.event_for(&signal));
                    if let Some(event) = event {
                        if events.send(event).await.is_err() {
                            return Ok(());
                        }
                    }
                }
                change = owner_changes.next() => {
                    change.ok_or_else(bus_closed)?;
                    return Err(BackendError::Unavailable("kdeconnectd left the bus".to_string()));
                }
            }
        }
    }
}

fn match_rules() -> Result<Vec<MatchRule<'static>>, zbus::Error> {
    [
        DAEMON_INTERFACE,
        DEVICE_INTERFACE,
        BATTERY_INTERFACE,
        CELLULAR_INTERFACE,
    ]
    .into_iter()
    .map(|interface| {
        MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(SERVICE)
            .interface(interface)
            .build()
    })
    .collect()
}

/// What a signal means for the model, if anything.
fn classify(
    signal: &Message,
    nearby: bool,
    shown: &HashSet<String>,
) -> Option<KdeConnectBackendEvent> {
    let header = signal.header();
    let interface = header.interface()?.as_str();
    let member = header.member()?.as_str();
    let body = signal.body();

    if interface == DAEMON_INTERFACE {
        let changed = match member {
            // A device that asks to pair shows even while the dropdown is
            // closed, and its pairing changes are device signals.
            "pairingRequestsChanged" => true,
            "deviceAdded" | "deviceRemoved" => body
                .deserialize::<(String,)>()
                .is_ok_and(|(id,)| nearby || shown.contains(&id)),
            "deviceVisibilityChanged" => body
                .deserialize::<(String, bool)>()
                .is_ok_and(|(id, _)| nearby || shown.contains(&id)),
            _ => false,
        };
        return changed.then_some(KdeConnectBackendEvent::Changed);
    }

    let device = device_id(header.path()?.as_str())?.to_string();
    match (interface, member) {
        (BATTERY_INTERFACE, "refreshed") => {
            let (charging, charge) = body.deserialize::<(bool, i32)>().ok()?;
            Some(KdeConnectBackendEvent::Battery {
                device,
                charge,
                charging,
            })
        }
        (CELLULAR_INTERFACE, "refreshed") => {
            let (network, strength) = body.deserialize::<(String, i32)>().ok()?;
            Some(KdeConnectBackendEvent::Cellular {
                device,
                network,
                strength,
            })
        }
        (DEVICE_INTERFACE, "pairingFailed") => {
            let (message,) = body.deserialize::<(String,)>().ok()?;
            Some(KdeConnectBackendEvent::PairingFailed { device, message })
        }
        // A request from a stranger arrives here before the daemon's
        // `pairingRequestsChanged`.
        (DEVICE_INTERFACE, "pairStateChanged") => Some(KdeConnectBackendEvent::Changed),
        (
            DEVICE_INTERFACE,
            "reachableChanged" | "nameChanged" | "typeChanged" | "pluginsChanged" | "linksChanged",
        ) if nearby || shown.contains(&device) => Some(KdeConnectBackendEvent::Changed),
        _ => None,
    }
}

fn device_path(id: &str) -> String {
    format!("{DEVICES_PATH}{id}")
}

/// The device id in a device or plugin object path.
fn device_id(path: &str) -> Option<&str> {
    let rest = path.strip_prefix(DEVICES_PATH)?;
    let id = rest.split('/').next()?;
    (!id.is_empty()).then_some(id)
}

fn device_from_properties(id: &str, properties: &Properties) -> KdeConnectDevice {
    let pair_state = PairState::from_index(get_int(properties, "pairState").unwrap_or(0));
    // Outside a pairing the property holds a translated sentence.
    let verification_key = if pair_state.is_pending() {
        get_string(properties, "verificationKey").unwrap_or_default()
    } else {
        String::new()
    };
    let reachable = get_bool(properties, "isReachable");
    KdeConnectDevice {
        id: id.to_string(),
        name: get_string(properties, "name").unwrap_or_else(|| "Unknown device".to_string()),
        kind: DeviceKind::from_type(&get_string(properties, "type").unwrap_or_default()),
        reachable,
        pair_state,
        verification_key,
        link: reachable
            .then(|| LinkKind::from_providers(&get_strings(properties, "activeProviderNames")))
            .flatten(),
        ..KdeConnectDevice::default()
    }
}

/// Which plugins report values that the read fetches next.
#[derive(Debug, PartialEq, Eq)]
struct Reports {
    battery: bool,
    cellular: bool,
}

/// Marks what the loaded plugins offer.
fn apply_plugins(
    device: &mut KdeConnectDevice,
    loaded: &[String],
    supported: &[String],
) -> Reports {
    let has = |name: &str| loaded.iter().any(|plugin| plugin == name);
    device.can_ring = has(FIND_PLUGIN);
    device.can_send_clipboard = has(CLIPBOARD_PLUGIN);
    device.can_browse = has(SFTP_PLUGIN);
    // A plugin loads when it is on and both sides support it.
    let switch = |plugin: Plugin| {
        supported
            .iter()
            .any(|name| name == plugin.id())
            .then(|| has(plugin.id()))
    };
    device.notifications = switch(Plugin::Notifications);
    device.send_notifications = switch(Plugin::SendNotifications);
    Reports {
        battery: has(BATTERY_PLUGIN),
        cellular: has(CELLULAR_PLUGIN),
    }
}

fn battery_from_properties(properties: &Properties) -> Option<DeviceBattery> {
    DeviceBattery::from_report(
        get_int(properties, "charge")?,
        get_bool(properties, "isCharging"),
    )
}

fn cellular_from_properties(properties: &Properties) -> Option<Cellular> {
    Cellular::from_report(
        &get_string(properties, "cellularNetworkType")?,
        get_int(properties, "cellularNetworkStrength").unwrap_or(-1),
    )
}

fn has_new_owner(change: &Message) -> bool {
    change
        .body()
        .deserialize::<(String, String, String)>()
        .is_ok_and(|(_, _, owner)| !owner.is_empty())
}

fn get_bool(properties: &Properties, name: &str) -> bool {
    properties
        .get(name)
        .and_then(|value| bool::try_from(value).ok())
        .unwrap_or(false)
}

fn get_int(properties: &Properties, name: &str) -> Option<i32> {
    properties
        .get(name)
        .and_then(|value| i32::try_from(value).ok())
}

fn get_string(properties: &Properties, name: &str) -> Option<String> {
    properties
        .get(name)
        .and_then(|value| <&str>::try_from(value).ok())
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn get_strings(properties: &Properties, name: &str) -> Vec<String> {
    properties
        .get(name)
        .and_then(|value| value.try_clone().ok())
        .and_then(|value| Vec::<String>::try_from(value).ok())
        .unwrap_or_default()
}

async fn timed<T>(limit: Duration, call: impl Future<Output = T>) -> Result<T, BackendError> {
    tokio::time::timeout(limit, call)
        .await
        .map_err(|_| message(NO_ANSWER))
}

/// A device or plugin object that is not there.
const GONE: &str = "gone";

fn call_error(error: zbus::Error) -> BackendError {
    if let zbus::Error::MethodError(name, detail, _) = &error {
        let name = name.as_str();
        tracing::debug!(
            name,
            detail = detail.as_deref().unwrap_or_default(),
            "a kdeconnectd call failed"
        );
        if matches!(
            name,
            "org.freedesktop.DBus.Error.UnknownObject"
                | "org.freedesktop.DBus.Error.UnknownMethod"
                | "org.freedesktop.DBus.Error.UnknownInterface"
        ) {
            return BackendError::Unsupported {
                backend: "kdeconnectd",
                capability: GONE,
            };
        }
    }
    dbus_error(error)
}

fn is_gone(error: &BackendError) -> bool {
    matches!(
        error,
        BackendError::Unsupported {
            capability: GONE,
            ..
        }
    )
}

/// An action on a device whose plugin is no longer loaded.
fn not_connected(error: BackendError) -> BackendError {
    if is_gone(&error) {
        message(NOT_CONNECTED)
    } else {
        error
    }
}

fn message(text: &str) -> BackendError {
    BackendError::Message(text.to_string())
}

fn bus_closed() -> BackendError {
    BackendError::Unavailable("the session bus connection ended".to_string())
}

fn dbus_error(error: impl Into<zbus::Error>) -> BackendError {
    BackendError::Unavailable(error.into().to_string())
}

#[cfg(test)]
mod tests {
    use zbus::Variant;

    use super::*;

    fn properties(entries: Vec<(&str, Variant<'static>)>) -> Properties {
        entries
            .into_iter()
            .map(|(name, value)| (name.to_string(), OwnedVariant::try_from(value).unwrap()))
            .collect()
    }

    fn signal<B: serde::Serialize + DynamicType>(
        path: &str,
        interface: &str,
        member: &str,
        body: &B,
    ) -> Message {
        Message::signal(path, interface, member)
            .build(body)
            .unwrap()
    }

    #[test]
    fn the_match_rules_are_valid() {
        assert_eq!(match_rules().unwrap().len(), 4);
    }

    #[test]
    fn a_device_reads_from_its_properties() {
        let device = device_from_properties(
            "abc",
            &properties(vec![
                ("name", Variant::from("Pixel")),
                ("type", Variant::from("phone")),
                ("isReachable", Variant::from(true)),
                ("pairState", Variant::from(3i32)),
                (
                    "verificationKey",
                    Variant::from("Pairing is not in progress"),
                ),
                (
                    "activeProviderNames",
                    Variant::from(vec!["LanLinkProvider".to_string()]),
                ),
            ]),
        );
        assert_eq!(device.name, "Pixel");
        assert_eq!(device.kind, DeviceKind::Phone);
        assert!(device.is_connected());
        assert_eq!(device.verification_key, "");
        assert_eq!(device.link, Some(LinkKind::Network));
    }

    #[test]
    fn a_switch_shows_only_for_a_supported_plugin() {
        let mut device = KdeConnectDevice::default();
        let loaded = vec![FIND_PLUGIN.to_string(), BATTERY_PLUGIN.to_string()];
        let supported = vec![
            Plugin::Notifications.id().to_string(),
            FIND_PLUGIN.to_string(),
        ];
        let reports = apply_plugins(&mut device, &loaded, &supported);
        assert!(device.can_ring && !device.can_browse);
        assert_eq!(
            reports,
            Reports {
                battery: true,
                cellular: false
            }
        );
        assert_eq!(device.notifications, Some(false));
        assert_eq!(device.send_notifications, None);
    }

    #[test]
    fn reports_carry_their_values() {
        let battery = signal(
            "/modules/kdeconnect/devices/abc/battery",
            BATTERY_INTERFACE,
            "refreshed",
            &(true, 54i32),
        );
        assert_eq!(
            classify(&battery, false, &HashSet::new()),
            Some(KdeConnectBackendEvent::Battery {
                device: "abc".to_string(),
                charge: 54,
                charging: true,
            })
        );
    }

    #[test]
    fn strangers_wake_the_service_only_while_they_are_shown() {
        let shown = HashSet::from(["phone".to_string()]);
        let visible = |id: &str| {
            signal(
                DAEMON_PATH,
                DAEMON_INTERFACE,
                "deviceVisibilityChanged",
                &(id, true),
            )
        };
        assert!(classify(&visible("phone"), false, &shown).is_some());
        assert!(classify(&visible("stranger"), false, &shown).is_none());
        assert!(classify(&visible("stranger"), true, &shown).is_some());

        let asks = signal(
            "/modules/kdeconnect/devices/stranger",
            DEVICE_INTERFACE,
            "pairStateChanged",
            &(2i32,),
        );
        assert!(classify(&asks, false, &shown).is_some());
        let renamed = signal(
            "/modules/kdeconnect/devices/stranger",
            DEVICE_INTERFACE,
            "nameChanged",
            &("Laptop",),
        );
        assert!(classify(&renamed, false, &shown).is_none());
        let named = signal(
            DAEMON_PATH,
            DAEMON_INTERFACE,
            "announcedNameChanged",
            &("pc",),
        );
        assert!(classify(&named, true, &shown).is_none());
    }
}
