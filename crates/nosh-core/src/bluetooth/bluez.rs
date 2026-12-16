//! The BlueZ D-Bus backend.
//!
//! One `GetManagedObjects` call returns adapters, devices and batteries. The
//! match rules name those three interfaces, so GATT and media traffic never
//! wakes the shell, and changes to properties it does not show are dropped.

use std::collections::HashMap;
use std::future::Future;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_channel::Sender;
use async_trait::async_trait;
use futures_util::stream::select_all;
use futures_util::StreamExt;
use tokio::sync::OnceCell;
use zbus::message::Type;
use zbus::proxy::SignalStream;
use zbus::{MatchRule, Message, MessageStream, ObjectPath, OwnedObjectPath, OwnedVariant, Variant};

use crate::bluetooth::agent::{PairingAgent, AGENT_CAPABILITY, AGENT_PATH};
use crate::bluetooth::backend::{AgentRequest, BluetoothBackend, BluetoothBackendEvent};
use crate::bluetooth::model::{sort_devices, BluetoothDevice, BluetoothModel};
use crate::error::BackendError;
use crate::network::rfkill::{self, RfkillKind};

const BLUEZ_SERVICE: &str = "org.bluez";
const BLUEZ_PATH: &str = "/org/bluez";
const ADAPTER_INTERFACE: &str = "org.bluez.Adapter1";
const DEVICE_INTERFACE: &str = "org.bluez.Device1";
const BATTERY_INTERFACE: &str = "org.bluez.Battery1";
const AGENT_MANAGER_INTERFACE: &str = "org.bluez.AgentManager1";
const OBJECT_MANAGER_INTERFACE: &str = "org.freedesktop.DBus.ObjectManager";
const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";
const DBUS_SERVICE: &str = "org.freedesktop.DBus";
const DBUS_PATH: &str = "/org/freedesktop/DBus";

const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// Powering an adapter and reaching a device wait for the radio.
const RADIO_TIMEOUT: Duration = Duration::from_secs(60);
/// BlueZ learns about an unblocked radio a moment after the kernel does.
const UNBLOCK_RETRIES: u32 = 4;
const UNBLOCK_DELAY: Duration = Duration::from_millis(250);

const NOT_REACHED: &str = "No answer. Check that the device is on and in range";
const NO_SERVICE: &str = "The device offers nothing this computer can use";

type Properties = HashMap<String, OwnedVariant>;
type Interfaces = HashMap<String, Properties>;
type ManagedObjects = HashMap<OwnedObjectPath, Interfaces>;

#[derive(Default)]
pub struct BluezBackend {
    connection: OnceCell<zbus::Connection>,
    /// Whether the last read asked for nearby devices.
    nearby: AtomicBool,
}

impl BluezBackend {
    pub fn new() -> Self {
        Self::default()
    }

    async fn connection(&self) -> Result<&zbus::Connection, BackendError> {
        self.connection
            .get_or_try_init(zbus::Connection::system)
            .await
            .map_err(dbus_error)
    }

    async fn proxy<'a>(
        &self,
        path: &'a str,
        interface: &'static str,
    ) -> Result<zbus::Proxy<'a>, BackendError> {
        let connection = self.connection().await?;
        zbus::Proxy::new(connection, BLUEZ_SERVICE, path, interface)
            .await
            .map_err(dbus_error)
    }

    async fn objects(&self) -> Result<ManagedObjects, BackendError> {
        let proxy = self.proxy("/", OBJECT_MANAGER_INTERFACE).await?;
        timed(
            CALL_TIMEOUT,
            proxy.call::<_, _, ManagedObjects>("GetManagedObjects", &()),
        )
        .await?
        .map_err(dbus_error)
    }

    async fn adapter(&self) -> Result<OwnedObjectPath, BackendError> {
        let objects = self.objects().await?;
        pick_adapter(&objects)
            .map(|(path, _)| path.clone())
            .ok_or_else(|| message("No Bluetooth adapter"))
    }

    async fn adapter_call(&self, method: &str) -> Result<(), BackendError> {
        let adapter = self.adapter().await?;
        let proxy = self.proxy(adapter.as_str(), ADAPTER_INTERFACE).await?;
        finish(timed(CALL_TIMEOUT, proxy.call(method, &())).await?)
    }

    async fn device_call(
        &self,
        device: &str,
        method: &str,
        limit: Duration,
    ) -> Result<(), BackendError> {
        let proxy = self.proxy(device, DEVICE_INTERFACE).await?;
        finish(timed(limit, proxy.call(method, &())).await?)
    }

    async fn set_property(
        &self,
        path: &str,
        interface: &'static str,
        name: &str,
        value: bool,
    ) -> Result<(), BackendError> {
        let proxy = self.proxy(path, PROPERTIES_INTERFACE).await?;
        let arguments = (interface, name, Variant::from(value));
        finish(timed(RADIO_TIMEOUT, proxy.call("Set", &arguments)).await?)
    }

    async fn power_on(&self) -> Result<(), BackendError> {
        let unblocked = unblock_radio(Path::new(rfkill::RFKILL_ROOT))?;
        let adapter = self.adapter().await?;
        let mut retries = if unblocked { UNBLOCK_RETRIES } else { 0 };
        loop {
            let result = self
                .set_property(adapter.as_str(), ADAPTER_INTERFACE, "Powered", true)
                .await;
            if result.is_ok() || retries == 0 {
                return result;
            }
            retries -= 1;
            tokio::time::sleep(UNBLOCK_DELAY).await;
        }
    }

    async fn register_agent(&self, agent: PairingAgent) -> Result<(), BackendError> {
        let server = self.connection().await?.object_server();
        // An aborted pairing can leave its agent behind.
        let _ = server.remove::<PairingAgent, _>(AGENT_PATH).await;
        server.at(AGENT_PATH, agent).await.map_err(dbus_error)?;

        let manager = self.proxy(BLUEZ_PATH, AGENT_MANAGER_INTERFACE).await?;
        let path = ObjectPath::from_static_str(AGENT_PATH).map_err(dbus_error)?;
        let registered = timed(
            CALL_TIMEOUT,
            manager.call("RegisterAgent", &(path, AGENT_CAPABILITY)),
        )
        .await?;
        finish(registered)
    }

    async fn unregister_agent(&self) -> Result<(), BackendError> {
        let manager = self.proxy(BLUEZ_PATH, AGENT_MANAGER_INTERFACE).await?;
        let path = ObjectPath::from_static_str(AGENT_PATH).map_err(dbus_error)?;
        let unregistered = timed(
            CALL_TIMEOUT,
            manager.call::<_, _, ()>("UnregisterAgent", &(path,)),
        )
        .await;
        let server = self.connection().await?.object_server();
        let _ = server.remove::<PairingAgent, _>(AGENT_PATH).await;
        finish(unregistered?)
    }

    async fn name_owner_changes(
        &self,
    ) -> Result<(zbus::Proxy<'_>, SignalStream<'_>), BackendError> {
        let connection = self.connection().await?;
        let dbus = zbus::Proxy::new(connection, DBUS_SERVICE, DBUS_PATH, DBUS_SERVICE)
            .await
            .map_err(dbus_error)?;
        let changes = dbus
            .receive_signal_with_args("NameOwnerChanged", &[(0, BLUEZ_SERVICE)])
            .await
            .map_err(dbus_error)?;
        Ok((dbus, changes))
    }
}

#[async_trait]
impl BluetoothBackend for BluezBackend {
    fn name(&self) -> &'static str {
        "bluez"
    }

    async fn wait_available(&self) -> Result<(), BackendError> {
        let (dbus, mut changes) = self.name_owner_changes().await?;
        // Asking the bus does not start the daemon, unlike calling it.
        let mut running: bool = timed(CALL_TIMEOUT, dbus.call("NameHasOwner", &(BLUEZ_SERVICE,)))
            .await?
            .map_err(dbus_error)?;
        while !running {
            let change = changes.next().await.ok_or_else(bus_closed)?;
            running = has_new_owner(&change);
        }
        Ok(())
    }

    async fn read(&self, nearby: bool) -> Result<BluetoothModel, BackendError> {
        self.nearby.store(nearby, Ordering::Relaxed);
        Ok(model_from_objects(&self.objects().await?, nearby))
    }

    async fn set_powered(&self, powered: bool) -> Result<(), BackendError> {
        if powered {
            return self.power_on().await;
        }
        for (path, properties) in adapters(&self.objects().await?) {
            if get_bool(properties, "Powered") {
                self.set_property(path.as_str(), ADAPTER_INTERFACE, "Powered", false)
                    .await?;
            }
        }
        Ok(())
    }

    async fn set_scanning(&self, scanning: bool) -> Result<(), BackendError> {
        self.adapter_call(if scanning {
            "StartDiscovery"
        } else {
            "StopDiscovery"
        })
        .await
    }

    async fn connect(&self, device: &str) -> Result<(), BackendError> {
        self.device_call(device, "Connect", RADIO_TIMEOUT).await
    }

    async fn disconnect(&self, device: &str) -> Result<(), BackendError> {
        self.device_call(device, "Disconnect", RADIO_TIMEOUT).await
    }

    async fn pair(&self, device: &str, requests: Sender<AgentRequest>) -> Result<(), BackendError> {
        let agent = PairingAgent {
            device: device.to_string(),
            requests,
        };
        self.register_agent(agent).await?;
        let paired = self.device_call(device, "Pair", RADIO_TIMEOUT * 2).await;
        if let Err(error) = self.unregister_agent().await {
            tracing::debug!(%error, "unregistering the pairing agent failed");
        }
        paired?;

        // Without trust, BlueZ asks an agent each time the device reconnects.
        if let Err(error) = self
            .set_property(device, DEVICE_INTERFACE, "Trusted", true)
            .await
        {
            tracing::warn!(%error, "trusting a paired device failed");
        }
        if let Err(error) = self.connect(device).await {
            tracing::debug!(%error, "a paired device did not connect");
        }
        Ok(())
    }

    async fn cancel_pairing(&self, device: &str) -> Result<(), BackendError> {
        self.device_call(device, "CancelPairing", CALL_TIMEOUT)
            .await
    }

    async fn forget(&self, device: &str) -> Result<(), BackendError> {
        let path = ObjectPath::try_from(device).map_err(dbus_error)?;
        let (adapter, _) = device
            .rsplit_once('/')
            .ok_or_else(|| message("Unknown device"))?;
        let proxy = self.proxy(adapter, ADAPTER_INTERFACE).await?;
        finish(timed(CALL_TIMEOUT, proxy.call("RemoveDevice", &(path,))).await?)
    }

    async fn watch(&self, events: Sender<BluetoothBackendEvent>) -> Result<(), BackendError> {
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

        if events.send(BluetoothBackendEvent::Ready).await.is_err() {
            return Ok(());
        }
        loop {
            tokio::select! {
                signal = signals.next() => {
                    let signal = signal.ok_or_else(bus_closed)?;
                    let nearby = self.nearby.load(Ordering::Relaxed);
                    if signal.is_ok_and(|signal| is_shown(&signal, nearby))
                        && events.send(BluetoothBackendEvent::Changed).await.is_err()
                    {
                        return Ok(());
                    }
                }
                change = owner_changes.next() => {
                    change.ok_or_else(bus_closed)?;
                    return Err(BackendError::Unavailable("BlueZ left the bus".to_string()));
                }
            }
        }
    }
}

fn match_rules() -> Result<Vec<MatchRule<'static>>, zbus::Error> {
    let mut rules = vec![MatchRule::builder()
        .msg_type(Type::Signal)
        .sender(BLUEZ_SERVICE)
        .interface(OBJECT_MANAGER_INTERFACE)
        .build()?];
    for interface in [ADAPTER_INTERFACE, DEVICE_INTERFACE, BATTERY_INTERFACE] {
        let rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(BLUEZ_SERVICE)
            .interface(PROPERTIES_INTERFACE)
            .member("PropertiesChanged")
            .arg(0, interface)
            .build()?;
        rules.push(rule);
    }
    Ok(rules)
}

/// Whether a signal can change the model. Advertisements update the signal
/// strength and payload of every device in range, which the UI does not show.
fn is_shown(signal: &Message, nearby: bool) -> bool {
    let header = signal.header();
    let body = signal.body();
    match header.member().map(|member| member.as_str()) {
        Some("PropertiesChanged") => body
            .deserialize::<(String, Properties, Vec<String>)>()
            .is_ok_and(|(_, changed, invalidated)| {
                changed.keys().chain(&invalidated).any(|name| {
                    matches!(
                        name.as_str(),
                        "Powered"
                            | "Alias"
                            | "Name"
                            | "Icon"
                            | "Paired"
                            | "Connected"
                            | "Percentage"
                    )
                })
            }),
        Some("InterfacesAdded") => body
            .deserialize::<(OwnedObjectPath, Interfaces)>()
            .is_ok_and(|(_, added)| {
                added.contains_key(ADAPTER_INTERFACE)
                    || added.contains_key(BATTERY_INTERFACE)
                    || added
                        .get(DEVICE_INTERFACE)
                        .is_some_and(|device| nearby || is_known(device))
            }),
        Some("InterfacesRemoved") => body
            .deserialize::<(OwnedObjectPath, Vec<String>)>()
            .is_ok_and(|(_, removed)| {
                removed.iter().any(|name| {
                    matches!(
                        name.as_str(),
                        ADAPTER_INTERFACE | DEVICE_INTERFACE | BATTERY_INTERFACE
                    )
                })
            }),
        _ => false,
    }
}

fn has_new_owner(change: &Message) -> bool {
    change
        .body()
        .deserialize::<(String, String, String)>()
        .is_ok_and(|(_, _, owner)| !owner.is_empty())
}

/// Lifts a soft block, which BlueZ cannot do itself. Returns whether there was
/// one.
fn unblock_radio(root: &Path) -> Result<bool, BackendError> {
    let radios = rfkill::read_devices(root).unwrap_or_default();
    let mut radios = radios
        .iter()
        .filter(|radio| radio.kind == RfkillKind::Bluetooth)
        .peekable();
    if radios.peek().is_some() && radios.clone().all(|radio| radio.hard_blocked) {
        return Err(message("Bluetooth is blocked by a hardware switch"));
    }
    if !radios.any(|radio| radio.soft_blocked) {
        return Ok(false);
    }
    let failures = rfkill::unblock_kind_via(
        root,
        RfkillKind::Bluetooth,
        Path::new(rfkill::RFKILL_DEVICE),
    );
    if let Some((radio, error)) = failures.first() {
        tracing::warn!(%radio, %error, "unblocking the Bluetooth radio failed");
        return Err(message("No permission to unblock the Bluetooth radio"));
    }
    Ok(true)
}

fn adapters(objects: &ManagedObjects) -> Vec<(&OwnedObjectPath, &Properties)> {
    let mut adapters: Vec<_> = objects
        .iter()
        .filter_map(|(path, interfaces)| Some((path, interfaces.get(ADAPTER_INTERFACE)?)))
        .collect();
    adapters.sort_by_key(|(path, _)| path.as_str());
    adapters
}

/// The first adapter that is on, or else the first one.
fn pick_adapter(objects: &ManagedObjects) -> Option<(&OwnedObjectPath, &Properties)> {
    let adapters = adapters(objects);
    adapters
        .iter()
        .find(|(_, properties)| get_bool(properties, "Powered"))
        .or(adapters.first())
        .copied()
}

fn model_from_objects(objects: &ManagedObjects, nearby: bool) -> BluetoothModel {
    let Some((adapter, properties)) = pick_adapter(objects) else {
        return BluetoothModel::default();
    };
    let prefix = format!("{}/", adapter.as_str());
    let mut devices: Vec<BluetoothDevice> = objects
        .iter()
        .filter(|(path, _)| path.as_str().starts_with(&prefix))
        .filter_map(|(path, interfaces)| device(path.as_str(), interfaces, nearby))
        .collect();
    sort_devices(&mut devices);
    BluetoothModel {
        available: true,
        powered: get_bool(properties, "Powered"),
        scanning: false,
        devices,
    }
}

fn device(path: &str, interfaces: &Interfaces, nearby: bool) -> Option<BluetoothDevice> {
    let properties = interfaces.get(DEVICE_INTERFACE)?;
    // A nameless stranger is a beacon or a tracker, which nobody can pick from
    // a list of addresses.
    if !is_known(properties) && !(nearby && properties.contains_key("Name")) {
        return None;
    }
    let battery = interfaces
        .get(BATTERY_INTERFACE)
        .and_then(|battery| battery.get("Percentage"))
        .and_then(|value| u8::try_from(value.clone()).ok());
    Some(BluetoothDevice {
        id: path.to_string(),
        name: get_string(properties, "Alias").unwrap_or_else(|| "Unknown device".to_string()),
        icon_name: get_string(properties, "Icon").map_or_else(
            || "bluetooth-symbolic".to_string(),
            |icon| format!("{icon}-symbolic"),
        ),
        paired: get_bool(properties, "Paired"),
        connected: get_bool(properties, "Connected"),
        battery,
        activity: None,
    })
}

fn is_known(device: &Properties) -> bool {
    get_bool(device, "Paired") || get_bool(device, "Connected")
}

fn get_bool(properties: &Properties, name: &str) -> bool {
    properties
        .get(name)
        .and_then(|value| bool::try_from(value.clone()).ok())
        .unwrap_or(false)
}

fn get_string(properties: &Properties, name: &str) -> Option<String> {
    properties
        .get(name)
        .and_then(|value| String::try_from(value.clone()).ok())
        .filter(|value| !value.is_empty())
}

async fn timed<T>(limit: Duration, call: impl Future<Output = T>) -> Result<T, BackendError> {
    tokio::time::timeout(limit, call)
        .await
        .map_err(|_| message(NOT_REACHED))
}

/// The result of a user action. One that is already done or under way is not
/// a failure.
fn finish(result: Result<(), zbus::Error>) -> Result<(), BackendError> {
    let Err(error) = result else {
        return Ok(());
    };
    let zbus::Error::MethodError(name, detail, _) = &error else {
        return Err(dbus_error(error));
    };
    let name = name.as_str();
    let detail = detail.as_deref().unwrap_or_default();
    match failure_text(name, detail) {
        None => Ok(()),
        Some(text) => {
            tracing::debug!(name, detail, "a BlueZ call failed");
            Err(message(text))
        }
    }
}

fn failure_text(name: &str, detail: &str) -> Option<&'static str> {
    let text = match name.strip_prefix("org.bluez.Error.").unwrap_or(name) {
        "AlreadyConnected" | "AlreadyExists" | "InProgress" | "NotConnected" => return None,
        "NotReady" => "Bluetooth is off",
        "AuthenticationCanceled" => "The pairing was cancelled",
        "AuthenticationRejected" => "The device refused to pair",
        "AuthenticationFailed" => "Pairing failed. Check the code and try again",
        "AuthenticationTimeout" | "ConnectionAttemptFailed" => NOT_REACHED,
        "BREDR.ProfileUnavailable" | "NotAvailable" => NO_SERVICE,
        _ if detail.contains("profile-unavailable") => NO_SERVICE,
        _ if detail.contains("timeout") || detail.contains("Host is down") => NOT_REACHED,
        _ => "The Bluetooth request failed",
    };
    Some(text)
}

fn message(text: &str) -> BackendError {
    BackendError::Message(text.to_string())
}

fn bus_closed() -> BackendError {
    BackendError::Unavailable("the system bus connection ended".to_string())
}

fn dbus_error(error: impl Into<zbus::Error>) -> BackendError {
    BackendError::Unavailable(error.into().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn properties(entries: &[(&str, Variant<'static>)]) -> Properties {
        entries
            .iter()
            .map(|(name, value)| {
                let value = OwnedVariant::try_from(value.clone()).unwrap();
                (name.to_string(), value)
            })
            .collect()
    }

    fn object(path: &str, interfaces: Vec<(&str, Properties)>) -> (OwnedObjectPath, Interfaces) {
        let interfaces = interfaces
            .into_iter()
            .map(|(name, properties)| (name.to_string(), properties))
            .collect();
        (OwnedObjectPath::try_from(path).unwrap(), interfaces)
    }

    fn objects() -> ManagedObjects {
        ManagedObjects::from([
            object(
                "/org/bluez/hci0",
                vec![(ADAPTER_INTERFACE, properties(&[("Powered", false.into())]))],
            ),
            object(
                "/org/bluez/hci1",
                vec![(ADAPTER_INTERFACE, properties(&[("Powered", true.into())]))],
            ),
            object(
                "/org/bluez/hci1/dev_1",
                vec![
                    (
                        DEVICE_INTERFACE,
                        properties(&[
                            ("Alias", "Headphones".into()),
                            ("Icon", "audio-headset".into()),
                            ("Paired", true.into()),
                            ("Connected", true.into()),
                        ]),
                    ),
                    (
                        BATTERY_INTERFACE,
                        properties(&[("Percentage", 70u8.into())]),
                    ),
                ],
            ),
            object(
                "/org/bluez/hci1/dev_2",
                vec![(
                    DEVICE_INTERFACE,
                    properties(&[("Alias", "Phone".into()), ("Name", "Phone".into())]),
                )],
            ),
            object(
                "/org/bluez/hci1/dev_3",
                vec![(
                    DEVICE_INTERFACE,
                    properties(&[("Alias", "11-22-33-44-55-66".into())]),
                )],
            ),
        ])
    }

    #[test]
    fn the_adapter_that_is_on_is_shown() {
        let model = model_from_objects(&objects(), false);
        assert!(model.available && model.powered);
        assert_eq!(
            model.devices,
            [BluetoothDevice {
                id: "/org/bluez/hci1/dev_1".to_string(),
                name: "Headphones".to_string(),
                icon_name: "audio-headset-symbolic".to_string(),
                paired: true,
                connected: true,
                battery: Some(70),
                activity: None,
            }]
        );
        let none = ManagedObjects::new();
        assert_eq!(model_from_objects(&none, true), BluetoothModel::default());
    }

    #[test]
    fn nearby_devices_need_a_name() {
        let model = model_from_objects(&objects(), true);
        let names: Vec<&str> = model.devices.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["Headphones", "Phone"]);
    }

    fn signal<B: serde::Serialize + zbus::wire::DynamicType>(
        interface: &str,
        member: &str,
        body: &B,
    ) -> Message {
        Message::signal("/org/bluez/hci0", interface, member)
            .build(body)
            .unwrap()
    }

    #[test]
    fn the_match_rules_are_valid() {
        assert_eq!(match_rules().unwrap().len(), 4);
    }

    #[test]
    fn signal_strength_does_not_wake_the_service() {
        let changed = |name: &str| {
            let values = properties(&[(name, true.into())]);
            let body = (DEVICE_INTERFACE, values, Vec::<String>::new());
            signal(PROPERTIES_INTERFACE, "PropertiesChanged", &body)
        };
        assert!(is_shown(&changed("Connected"), false));
        assert!(!is_shown(&changed("RSSI"), true));
        assert!(!is_shown(&changed("ManufacturerData"), true));
    }

    #[test]
    fn strangers_wake_the_service_only_while_they_are_shown() {
        let added = |interface: &str, values: Properties| {
            let path = OwnedObjectPath::try_from("/org/bluez/hci0/dev_1").unwrap();
            let body = (path, HashMap::from([(interface.to_string(), values)]));
            signal(OBJECT_MANAGER_INTERFACE, "InterfacesAdded", &body)
        };
        let stranger = added(DEVICE_INTERFACE, properties(&[("Paired", false.into())]));
        assert!(is_shown(&stranger, true));
        assert!(!is_shown(&stranger, false));
        let paired = added(DEVICE_INTERFACE, properties(&[("Paired", true.into())]));
        assert!(is_shown(&paired, false));
        let service = added("org.bluez.GattService1", Properties::new());
        assert!(!is_shown(&service, true));
    }

    #[test]
    fn a_finished_action_is_not_a_failure() {
        assert_eq!(failure_text("org.bluez.Error.AlreadyConnected", ""), None);
        assert_eq!(
            failure_text("org.bluez.Error.Failed", "br-connection-page-timeout"),
            Some(NOT_REACHED)
        );
    }
}
