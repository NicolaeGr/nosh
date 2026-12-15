//! The UPower display device backend.
//!
//! Reads `org.freedesktop.UPower.Device` at the display device path on the
//! system bus. UPower always exports that path; on a machine without a battery
//! its `Type` is not a battery and the model shows the missing icon. The read
//! and the watch use the same path and one proxy, which lives as long as the
//! bus connection.

use std::collections::HashMap;

use async_channel::Sender;
use async_trait::async_trait;
use futures_util::StreamExt;
use tokio::sync::Mutex;
use zbus::OwnedVariant;

use crate::battery::backend::{BatteryBackend, BatteryBackendEvent};
use crate::battery::model::BatteryProperties;
use crate::error::BackendError;

pub const UPOWER_SERVICE: &str = "org.freedesktop.UPower";
pub const UPOWER_PATH: &str = "/org/freedesktop/UPower";
pub const UPOWER_INTERFACE: &str = "org.freedesktop.UPower";
pub const DEVICE_INTERFACE: &str = "org.freedesktop.UPower.Device";
pub const DISPLAY_DEVICE_PATH: &str = "/org/freedesktop/UPower/devices/DisplayDevice";
pub const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";

/// Reads the UPower display device over the system bus.
///
/// The connection and the device proxy are kept across reconnects, so a retry
/// after UPower left the bus does not open a new bus connection. A transport
/// error drops them and the next call connects again.
pub struct UpowerBackend {
    device: Mutex<Option<zbus::Proxy<'static>>>,
}

impl UpowerBackend {
    pub fn new() -> Self {
        Self {
            device: Mutex::new(None),
        }
    }

    /// The `org.freedesktop.DBus.Properties` proxy of the display device.
    async fn device(&self) -> Result<zbus::Proxy<'static>, BackendError> {
        let mut device = self.device.lock().await;
        if let Some(proxy) = device.as_ref() {
            return Ok(proxy.clone());
        }

        let connection = zbus::Connection::system()
            .await
            .map_err(|error| BackendError::Unavailable(error.to_string()))?;
        let proxy = zbus::Proxy::new(
            &connection,
            UPOWER_SERVICE,
            DISPLAY_DEVICE_PATH,
            PROPERTIES_INTERFACE,
        )
        .await
        .map_err(dbus_error)?;
        *device = Some(proxy.clone());
        Ok(proxy)
    }

    /// Maps a D-Bus error and forgets the connection when the bus itself
    /// failed, rather than UPower.
    async fn fail(&self, error: zbus::Error) -> BackendError {
        if matches!(error, zbus::Error::InputOutput(_)) {
            *self.device.lock().await = None;
        }
        dbus_error(error)
    }
}

impl Default for UpowerBackend {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl BatteryBackend for UpowerBackend {
    fn name(&self) -> &'static str {
        "upower"
    }

    async fn probe(&self) -> Result<(), BackendError> {
        self.read().await.map(|_| ())
    }

    async fn read(&self) -> Result<BatteryProperties, BackendError> {
        let proxy = self.device().await?;
        let values: HashMap<String, OwnedVariant> =
            match proxy.call("GetAll", &(DEVICE_INTERFACE,)).await {
                Ok(values) => values,
                Err(error) => return Err(self.fail(error).await),
            };
        Ok(properties_from_map(&values))
    }

    async fn watch(&self, events: Sender<BatteryBackendEvent>) -> Result<(), BackendError> {
        let proxy = self.device().await?;
        let mut stream = match proxy.receive_signal("PropertiesChanged").await {
            Ok(stream) => stream,
            Err(error) => return Err(self.fail(error).await),
        };
        // zbus keeps a well-known-name signal stream open across an owner
        // restart. Watch the owner explicitly so UPower coming back produces a
        // fresh snapshot instead of waiting for a property to change.
        let mut owner_changed = match proxy.receive_owner_changed().await {
            Ok(stream) => stream,
            Err(error) => return Err(self.fail(error).await),
        };

        // Both streams are subscribed. Nothing that changes from here on is
        // lost, so the service can read its first snapshot.
        if events.send(BatteryBackendEvent::Ready).await.is_err() {
            return Ok(());
        }

        loop {
            tokio::select! {
                message = stream.next() => {
                    let Some(message) = message else {
                        break;
                    };
                    let body = message.body();
                    let Ok((interface, _, _)) =
                        body.deserialize::<(String, HashMap<String, OwnedVariant>, Vec<String>)>()
                    else {
                        continue;
                    };

                    if interface != DEVICE_INTERFACE {
                        continue;
                    }

                    if events.send(BatteryBackendEvent::Changed).await.is_err() {
                        return Ok(());
                    }
                }
                owner = owner_changed.next() => {
                    match owner {
                        // The name has a new owner. Re-read the device.
                        Some(Some(_)) => {
                            if events
                                .send(BatteryBackendEvent::Reconnected)
                                .await
                                .is_err()
                            {
                                return Ok(());
                            }
                        }
                        // UPower left the bus. It is usually restarted or
                        // bus-activated right away, so keep the subscription
                        // and the last state, and wait for the new owner.
                        Some(None) => {
                            tracing::debug!("the UPower service left the bus");
                        }
                        // The bus connection ended.
                        None => break,
                    }
                }
            }
        }

        Err(BackendError::Unavailable(
            "the UPower signal stream ended".to_string(),
        ))
    }
}

fn dbus_error(error: zbus::Error) -> BackendError {
    BackendError::Unavailable(error.to_string())
}

fn properties_from_map(values: &HashMap<String, OwnedVariant>) -> BatteryProperties {
    BatteryProperties {
        kind: get::<u32>(values, "Type").unwrap_or_default(),
        percentage: get::<f64>(values, "Percentage").unwrap_or_default(),
        state: get::<u32>(values, "State").unwrap_or_default(),
        present: get::<bool>(values, "IsPresent").unwrap_or_default(),
        power_supply: get::<bool>(values, "PowerSupply").unwrap_or_default(),
        time_to_empty: get::<i64>(values, "TimeToEmpty").unwrap_or_default(),
        time_to_full: get::<i64>(values, "TimeToFull").unwrap_or_default(),
    }
}

fn get<T>(values: &HashMap<String, OwnedVariant>, key: &str) -> Option<T>
where
    for<'a> T: TryFrom<&'a OwnedVariant>,
{
    values.get(key).and_then(|value| T::try_from(value).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(entries: &[(&str, OwnedVariant)]) -> HashMap<String, OwnedVariant> {
        entries
            .iter()
            .map(|(key, value)| (key.to_string(), value.clone()))
            .collect()
    }

    fn value<T: Into<zbus::Variant<'static>>>(value: T) -> OwnedVariant {
        OwnedVariant::try_from(value.into()).unwrap()
    }

    #[test]
    fn all_device_properties_are_read() {
        let values = map(&[
            ("Type", value(2u32)),
            ("Percentage", value(54.5f64)),
            ("State", value(2u32)),
            ("IsPresent", value(true)),
            ("PowerSupply", value(true)),
            ("TimeToEmpty", value(3600i64)),
            ("TimeToFull", value(0i64)),
        ]);

        assert_eq!(
            properties_from_map(&values),
            BatteryProperties {
                kind: 2,
                percentage: 54.5,
                state: 2,
                present: true,
                power_supply: true,
                time_to_empty: 3600,
                time_to_full: 0,
            }
        );
    }

    #[test]
    fn missing_properties_use_defaults() {
        let values = map(&[("Percentage", value(10.0f64))]);

        assert_eq!(
            properties_from_map(&values),
            BatteryProperties {
                percentage: 10.0,
                ..BatteryProperties::default()
            }
        );
    }

    #[test]
    fn wrong_property_types_use_defaults() {
        let values = map(&[("Percentage", value("not a number"))]);

        assert_eq!(properties_from_map(&values).percentage, 0.0);
    }
}
