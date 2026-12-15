//! The `power-profiles-daemon` D-Bus backend.
//!
//! Reads `org.freedesktop.UPower.PowerProfiles` on the system bus, or the
//! older `net.hadess.PowerProfiles` name that power-profiles-daemon before
//! 0.20 and some tuned-ppd versions export. The daemon is a soft dependency: a
//! missing service only makes the control unavailable.

use std::collections::HashMap;
use std::future::Future;
use std::time::Duration;

use async_channel::Sender;
use async_trait::async_trait;
use futures_util::StreamExt;
use tokio::sync::Mutex;
use zbus::OwnedVariant;

use crate::error::BackendError;
use crate::power_profiles::backend::{PowerProfilesBackend, PowerProfilesBackendEvent};
use crate::power_profiles::model::{default_profiles, PowerProfile, PowerProfilesModel};

pub const POWER_PROFILES_SERVICE: &str = "org.freedesktop.UPower.PowerProfiles";
pub const POWER_PROFILES_PATH: &str = "/org/freedesktop/UPower/PowerProfiles";
pub const POWER_PROFILES_INTERFACE: &str = "org.freedesktop.UPower.PowerProfiles";
pub const LEGACY_POWER_PROFILES_SERVICE: &str = "net.hadess.PowerProfiles";
pub const LEGACY_POWER_PROFILES_PATH: &str = "/net/hadess/PowerProfiles";
pub const LEGACY_POWER_PROFILES_INTERFACE: &str = "net.hadess.PowerProfiles";
pub const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";

/// How long one D-Bus call may take before the daemon counts as unavailable.
const CALL_TIMEOUT: Duration = Duration::from_secs(3);

/// The bus name, object path and interface of one daemon API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DaemonName {
    service: &'static str,
    path: &'static str,
    interface: &'static str,
}

/// The names to try, current first.
const DAEMON_NAMES: [DaemonName; 2] = [
    DaemonName {
        service: POWER_PROFILES_SERVICE,
        path: POWER_PROFILES_PATH,
        interface: POWER_PROFILES_INTERFACE,
    },
    DaemonName {
        service: LEGACY_POWER_PROFILES_SERVICE,
        path: LEGACY_POWER_PROFILES_PATH,
        interface: LEGACY_POWER_PROFILES_INTERFACE,
    },
];

/// The daemon the probe found: its properties proxy and the interface the
/// read, the write and the change filter use.
#[derive(Clone)]
struct Daemon {
    properties: zbus::Proxy<'static>,
    interface: &'static str,
}

/// Reads and writes the active profile over the system bus.
///
/// The bus connection is kept across reconnects and dropped after a transport
/// error. Every probe picks the daemon name again, so switching between
/// power-profiles-daemon and tuned-ppd needs no restart.
pub struct DbusPowerProfilesBackend {
    connection: Mutex<Option<zbus::Connection>>,
    daemon: Mutex<Option<Daemon>>,
}

impl DbusPowerProfilesBackend {
    pub fn new() -> Self {
        Self {
            connection: Mutex::new(None),
            daemon: Mutex::new(None),
        }
    }

    async fn connection(&self) -> Result<zbus::Connection, BackendError> {
        let mut connection = self.connection.lock().await;
        if let Some(connection) = connection.as_ref() {
            return Ok(connection.clone());
        }
        let opened = timed(zbus::Connection::system()).await?;
        *connection = Some(opened.clone());
        Ok(opened)
    }

    /// The daemon the last probe found.
    async fn daemon(&self) -> Result<Daemon, BackendError> {
        self.daemon.lock().await.clone().ok_or_else(|| {
            BackendError::Unavailable("the power profiles daemon was not probed".to_string())
        })
    }

    /// Finds the first daemon name that answers and remembers it.
    async fn find_daemon(&self) -> Result<Daemon, BackendError> {
        let connection = self.connection().await?;
        let mut last_error = None;

        for name in DAEMON_NAMES {
            let attempt = async {
                let properties =
                    zbus::Proxy::new(&connection, name.service, name.path, PROPERTIES_INTERFACE)
                        .await?;
                properties
                    .call::<_, _, HashMap<String, OwnedVariant>>("GetAll", &(name.interface,))
                    .await?;
                Ok::<_, zbus::Error>(properties)
            };
            match self.call(attempt).await {
                Ok(properties) => {
                    let daemon = Daemon {
                        properties,
                        interface: name.interface,
                    };
                    *self.daemon.lock().await = Some(daemon.clone());
                    return Ok(daemon);
                }
                Err(error) => {
                    tracing::debug!(service = name.service, %error, "power profiles name did not answer");
                    last_error = Some(error);
                }
            }
        }

        *self.daemon.lock().await = None;
        Err(last_error.unwrap_or(BackendError::NoBackend))
    }

    /// Runs one D-Bus call with the timeout and drops the connection when the
    /// bus itself failed.
    async fn call<T>(
        &self,
        call: impl Future<Output = Result<T, zbus::Error>>,
    ) -> Result<T, BackendError> {
        match tokio::time::timeout(CALL_TIMEOUT, call).await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => {
                if matches!(error, zbus::Error::InputOutput(_)) {
                    *self.connection.lock().await = None;
                    *self.daemon.lock().await = None;
                }
                Err(dbus_error(error))
            }
            Err(_) => Err(timeout_error()),
        }
    }
}

impl Default for DbusPowerProfilesBackend {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl PowerProfilesBackend for DbusPowerProfilesBackend {
    fn name(&self) -> &'static str {
        "power-profiles-daemon"
    }

    async fn probe(&self) -> Result<(), BackendError> {
        self.find_daemon().await.map(|_| ())
    }

    async fn read(&self) -> Result<PowerProfilesModel, BackendError> {
        let daemon = self.daemon().await?;
        let values: HashMap<String, OwnedVariant> = self
            .call(daemon.properties.call("GetAll", &(daemon.interface,)))
            .await?;
        Ok(model_from_map(&values))
    }

    /// Writes the `ActiveProfile` property. A daemon error, such as an
    /// unknown profile, is returned as the daemon reported it.
    async fn set(&self, profile: &PowerProfile) -> Result<(), BackendError> {
        let daemon = self.daemon().await?;
        let value = zbus::Variant::from(profile.as_str());
        self.call(
            daemon
                .properties
                .call::<_, _, ()>("Set", &(daemon.interface, "ActiveProfile", value)),
        )
        .await
    }

    async fn watch(&self, events: Sender<PowerProfilesBackendEvent>) -> Result<(), BackendError> {
        let daemon = self.daemon().await?;
        let mut stream = self
            .call(daemon.properties.receive_signal("PropertiesChanged"))
            .await?;
        let mut owner_changed = self.call(daemon.properties.receive_owner_changed()).await?;

        // Both streams are subscribed, so the service can read its first
        // snapshot without missing a change.
        if events.send(PowerProfilesBackendEvent::Ready).await.is_err() {
            return Ok(());
        }

        loop {
            tokio::select! {
                message = stream.next() => {
                    let Some(message) = message else {
                        break;
                    };
                    let Ok((interface, _, _)) = message
                        .body()
                        .deserialize::<(String, HashMap<String, OwnedVariant>, Vec<String>)>()
                    else {
                        continue;
                    };

                    if interface != daemon.interface {
                        continue;
                    }

                    if events
                        .send(PowerProfilesBackendEvent::Changed)
                        .await
                        .is_err()
                    {
                        return Ok(());
                    }
                }
                owner = owner_changed.next() => {
                    match owner {
                        Some(Some(_)) => {
                            if events
                                .send(PowerProfilesBackendEvent::Reconnected)
                                .await
                                .is_err()
                            {
                                return Ok(());
                            }
                        }
                        Some(None) | None => break,
                    }
                }
            }
        }

        Err(BackendError::Unavailable(
            "the power profiles service left the bus".to_string(),
        ))
    }
}

/// Runs a D-Bus future with [`CALL_TIMEOUT`].
async fn timed<T>(call: impl Future<Output = Result<T, zbus::Error>>) -> Result<T, BackendError> {
    match tokio::time::timeout(CALL_TIMEOUT, call).await {
        Ok(result) => result.map_err(dbus_error),
        Err(_) => Err(timeout_error()),
    }
}

fn timeout_error() -> BackendError {
    BackendError::Unavailable("the power profiles daemon did not answer in time".to_string())
}

fn dbus_error(error: zbus::Error) -> BackendError {
    BackendError::Unavailable(error.to_string())
}

fn model_from_map(values: &HashMap<String, OwnedVariant>) -> PowerProfilesModel {
    let active = get_string(values, "ActiveProfile")
        .map(|value| PowerProfile::parse(&value))
        .unwrap_or_default();
    let profiles = profiles_from_map(values);
    let degraded = get_string(values, "PerformanceDegraded").filter(|value| !value.is_empty());

    PowerProfilesModel {
        active,
        profiles,
        degraded,
    }
}

fn profiles_from_map(values: &HashMap<String, OwnedVariant>) -> Vec<PowerProfile> {
    let Some(value) = values.get("Profiles") else {
        return default_profiles();
    };
    let Ok(entries) = Vec::<HashMap<String, OwnedVariant>>::try_from(value.clone()) else {
        return default_profiles();
    };

    let profiles: Vec<PowerProfile> = entries
        .iter()
        .filter_map(|entry| profile_name(entry).map(|value| PowerProfile::parse(&value)))
        .collect();
    if profiles.is_empty() {
        default_profiles()
    } else {
        profiles
    }
}

fn get_string(values: &HashMap<String, OwnedVariant>, key: &str) -> Option<String> {
    values
        .get(key)
        .and_then(|value| String::try_from(value.clone()).ok())
}

/// The entry key is `Profile` in current daemons. Accept the lower-case name
/// too so older dictionaries parse.
fn profile_name(entry: &HashMap<String, OwnedVariant>) -> Option<String> {
    get_string(entry, "Profile").or_else(|| get_string(entry, "profile"))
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

    fn profile_entry(name: &str) -> HashMap<String, OwnedVariant> {
        map(&[("Profile", value(name.to_string()))])
    }

    #[test]
    fn lower_case_profile_keys_are_accepted() {
        let values = map(&[
            ("ActiveProfile", value("balanced")),
            (
                "Profiles",
                value(vec![HashMap::from([(
                    "profile".to_string(),
                    value("balanced"),
                )])]),
            ),
        ]);

        assert_eq!(
            model_from_map(&values).profiles,
            vec![PowerProfile::Balanced]
        );
    }

    #[test]
    fn all_properties_are_read() {
        let values = map(&[
            ("ActiveProfile", value("performance")),
            (
                "Profiles",
                value(vec![
                    profile_entry("power-saver"),
                    profile_entry("balanced"),
                    profile_entry("performance"),
                ]),
            ),
            ("PerformanceDegraded", value("CPU throttled")),
        ]);

        let model = model_from_map(&values);
        assert_eq!(model.active, PowerProfile::Performance);
        assert_eq!(model.profiles, default_profiles());
        assert_eq!(model.degraded.as_deref(), Some("CPU throttled"));
    }

    #[test]
    fn an_empty_degraded_reason_is_none() {
        let values = map(&[
            ("ActiveProfile", value("balanced")),
            ("PerformanceDegraded", value("")),
        ]);

        assert_eq!(model_from_map(&values).degraded, None);
    }

    #[test]
    fn a_missing_profile_list_falls_back_to_the_canonical_order() {
        let values = map(&[("ActiveProfile", value("balanced"))]);

        assert_eq!(model_from_map(&values).profiles, default_profiles());
    }

    #[test]
    fn unknown_profiles_are_kept() {
        let values = map(&[
            ("ActiveProfile", value("turbo")),
            ("Profiles", value(vec![profile_entry("turbo")])),
        ]);

        let model = model_from_map(&values);
        assert_eq!(model.active, PowerProfile::Unknown("turbo".to_string()));
        assert_eq!(
            model.profiles,
            vec![PowerProfile::Unknown("turbo".to_string())]
        );
    }

    #[test]
    fn missing_properties_use_the_default_model() {
        assert_eq!(
            model_from_map(&HashMap::new()),
            PowerProfilesModel::default()
        );
    }
}
