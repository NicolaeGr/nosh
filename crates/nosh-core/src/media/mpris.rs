//! The MPRIS2 D-Bus backend.
//!
//! Every player publishes `org.mpris.MediaPlayer2.<name>`. The backend reads all
//! of them, watches the bus for player and property changes, and sends
//! transport commands to the player it reported. No player is not an error, so
//! the shell starts before any music app does.

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::time::Duration;

use async_channel::Sender;
use async_trait::async_trait;
use futures_util::TryStreamExt;
use tokio::sync::Mutex;
use zbus::message::Type;
use zbus::names::OwnedBusName;
use zbus::{Connection, MatchRule, MessageStream, OwnedObjectPath, OwnedVariant, Proxy, Variant};

use crate::error::BackendError;
use crate::media::backend::{MediaBackend, MediaBackendEvent};
use crate::media::model::{MediaModel, PlaybackStatus, PlayerPicker};

pub const MPRIS_PREFIX: &str = "org.mpris.MediaPlayer2.";
pub const MPRIS_PATH: &str = "/org/mpris/MediaPlayer2";
pub const PLAYER_INTERFACE: &str = "org.mpris.MediaPlayer2.Player";
pub const ROOT_INTERFACE: &str = "org.mpris.MediaPlayer2";
pub const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";

/// How long a player may take to answer one method call. A hung player must
/// not freeze the media service, so every call on the connection fails after
/// this long.
const METHOD_TIMEOUT: Duration = Duration::from_secs(2);
/// How long reading one player may take in all, as a guard on top of the
/// per-call timeout.
const PLAYER_READ_TIMEOUT: Duration = Duration::from_secs(3);

/// Reads and controls MPRIS players over the session bus.
pub struct MprisBackend {
    /// The session bus connection, opened on first use and dropped when the
    /// watch fails, so the next reconnect opens a fresh one.
    connection: Mutex<Option<Connection>>,
    picker: std::sync::Mutex<PlayerPicker>,
}

impl MprisBackend {
    pub fn new() -> Self {
        Self {
            connection: Mutex::new(None),
            picker: std::sync::Mutex::new(PlayerPicker::new()),
        }
    }

    async fn connection(&self) -> Result<Connection, BackendError> {
        let mut slot = self.connection.lock().await;
        if let Some(connection) = slot.as_ref() {
            return Ok(connection.clone());
        }
        let connection = zbus::connection::Builder::session()
            .method_timeout(METHOD_TIMEOUT)
            .build()
            .await
            .map_err(|error| BackendError::Unavailable(error.to_string()))?;
        *slot = Some(connection.clone());
        Ok(connection)
    }

    /// Forgets a connection that failed, so the next use opens a new one.
    async fn reset_connection(&self) {
        *self.connection.lock().await = None;
    }

    /// Reads every running player. `read` picks the one the shell shows.
    async fn players(&self, connection: &Connection) -> Result<Vec<MediaModel>, BackendError> {
        let dbus = zbus::fdo::DBusProxy::new(connection)
            .await
            .map_err(dbus_error)?;
        let names: Vec<OwnedBusName> = dbus
            .list_names()
            .await
            .map_err(|error| BackendError::Unavailable(error.to_string()))?;

        // Players are read concurrently, so one slow player delays the read
        // by at most the timeout instead of once per player.
        let reads = names
            .iter()
            .map(|name| name.as_str())
            .filter(|name| name.starts_with(MPRIS_PREFIX))
            .map(|name| async move {
                let result =
                    tokio::time::timeout(PLAYER_READ_TIMEOUT, read_player(connection, name))
                        .await
                        .unwrap_or_else(|_| {
                            Err(BackendError::Unavailable(
                                "the player did not answer".to_string(),
                            ))
                        });
                (name, result)
            });
        let mut players = Vec::new();
        for (name, result) in futures_util::future::join_all(reads).await {
            match result {
                Ok(model) => players.push(model),
                Err(error) => tracing::debug!(
                    player = name,
                    %error,
                    "an MPRIS player could not be read"
                ),
            }
        }
        Ok(players)
    }

    async fn player_proxy(&self, player: &str) -> Result<Proxy<'static>, BackendError> {
        let connection = self.connection().await?;
        Proxy::new_owned(
            connection,
            player.to_string(),
            MPRIS_PATH.to_string(),
            PLAYER_INTERFACE.to_string(),
        )
        .await
        .map_err(dbus_error)
    }

    async fn call_player(&self, player: &str, method: &str) -> Result<(), BackendError> {
        let proxy = self.player_proxy(player).await?;
        proxy
            .call::<_, _, ()>(method, &())
            .await
            .map_err(dbus_error)
    }
}

impl Default for MprisBackend {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl MediaBackend for MprisBackend {
    fn name(&self) -> &'static str {
        "mpris"
    }

    async fn probe(&self) -> Result<(), BackendError> {
        let _connection = self.connection().await?;
        Ok(())
    }

    async fn read(&self) -> Result<MediaModel, BackendError> {
        let connection = self.connection().await?;
        let players = self.players(&connection).await?;
        Ok(self
            .picker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pick(players))
    }

    async fn watch(&self, events: Sender<MediaBackendEvent>) -> Result<(), BackendError> {
        let connection = self.connection().await?;
        let result = watch_bus(&connection, events).await;
        if result.is_err() {
            self.reset_connection().await;
        }
        result
    }
    async fn play_pause(&self, player: &str) -> Result<(), BackendError> {
        self.call_player(player, "PlayPause").await
    }

    async fn next(&self, player: &str) -> Result<(), BackendError> {
        self.call_player(player, "Next").await
    }

    async fn previous(&self, player: &str) -> Result<(), BackendError> {
        self.call_player(player, "Previous").await
    }

    async fn seek(
        &self,
        player: &str,
        track_id: &str,
        position: Duration,
    ) -> Result<(), BackendError> {
        let proxy = self.player_proxy(player).await?;
        let target = position.as_micros().min(i64::MAX as u128) as i64;

        if let Ok(track) = OwnedObjectPath::try_from(track_id.to_string()) {
            let result = proxy
                .call::<_, _, ()>("SetPosition", &(track, target))
                .await;
            if result.is_ok() {
                return Ok(());
            }
        }

        // Without a track id only a relative seek works, so read the current
        // position. One property is enough: the full read is not needed.
        let current: i64 = proxy.get_property("Position").await.map_err(|error| {
            BackendError::Unavailable(format!("the position could not be read: {error}"))
        })?;
        proxy
            .call::<_, _, ()>("Seek", &(target - current))
            .await
            .map_err(dbus_error)
    }

    async fn set_volume(&self, player: &str, volume: f64) -> Result<(), BackendError> {
        let connection = self.connection().await?;
        let proxy = Proxy::new_owned(
            connection.clone(),
            player.to_string(),
            MPRIS_PATH.to_string(),
            PROPERTIES_INTERFACE.to_string(),
        )
        .await
        .map_err(dbus_error)?;
        proxy
            .call::<_, _, ()>(
                "Set",
                &(
                    PLAYER_INTERFACE,
                    "Volume",
                    Variant::from(volume.clamp(0.0, 1.0)),
                ),
            )
            .await
            .map_err(dbus_error)
    }
}

/// Reports player changes until the connection fails or `events` closes.
async fn watch_bus(
    connection: &Connection,
    events: Sender<MediaBackendEvent>,
) -> Result<(), BackendError> {
    let [name_rule, property_rule, seek_rule] = match_rules().map_err(dbus_error)?;

    let mut names = MessageStream::for_match_rule(name_rule, connection, NonZeroUsize::new(64))
        .await
        .map_err(dbus_error)?;
    let mut properties =
        MessageStream::for_match_rule(property_rule, connection, NonZeroUsize::new(256))
            .await
            .map_err(dbus_error)?;
    let mut seeked = MessageStream::for_match_rule(seek_rule, connection, NonZeroUsize::new(64))
        .await
        .map_err(dbus_error)?;

    loop {
        tokio::select! {
            message = names.try_next() => {
                let message = message.map_err(dbus_error)?;
                let Some(message) = message else { break };
                let Ok((name, _, _)) = message.body().deserialize::<(String, String, String)>() else {
                    continue;
                };
                if !name.starts_with(MPRIS_PREFIX) {
                    continue;
                }
                if events.send(MediaBackendEvent::Changed).await.is_err() {
                    return Ok(());
                }
            }
            message = properties.try_next() => {
                let message = message.map_err(dbus_error)?;
                let Some(message) = message else { break };
                if !is_mpris_path(&message) {
                    continue;
                }
                let Ok((interface, _, _)) = message
                    .body()
                    .deserialize::<(String, HashMap<String, OwnedVariant>, Vec<String>)>()
                else {
                    continue;
                };
                if interface != PLAYER_INTERFACE {
                    continue;
                }
                if events.send(MediaBackendEvent::Changed).await.is_err() {
                    return Ok(());
                }
            }
            message = seeked.try_next() => {
                let message = message.map_err(dbus_error)?;
                let Some(message) = message else { break };
                if !is_mpris_path(&message) {
                    continue;
                }
                if events.send(MediaBackendEvent::Changed).await.is_err() {
                    return Ok(());
                }
            }
        }
    }

    Err(BackendError::Unavailable(
        "the session bus left the player".to_string(),
    ))
}

/// The signals the watch reads. The bus only forwards owner changes of MPRIS
/// names and changes on the MPRIS object path. Only the player interface is
/// watched for properties; the root interface carries the identity, which a
/// player does not change while it runs, and every read fetches it anyway.
fn match_rules() -> zbus::Result<[MatchRule<'static>; 3]> {
    let name_rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender("org.freedesktop.DBus")
        .path("/org/freedesktop/DBus")
        .interface("org.freedesktop.DBus")
        .member("NameOwnerChanged")
        .arg0ns(ROOT_INTERFACE)
        .build()?;
    let property_rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .path(MPRIS_PATH)
        .interface(PROPERTIES_INTERFACE)
        .member("PropertiesChanged")
        .arg(0, PLAYER_INTERFACE)
        .build()?;
    let seek_rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .path(MPRIS_PATH)
        .interface(PLAYER_INTERFACE)
        .member("Seeked")
        .build()?;

    Ok([name_rule, property_rule, seek_rule])
}

async fn read_player(connection: &Connection, player: &str) -> Result<MediaModel, BackendError> {
    let (player_properties, root_properties) = tokio::join!(
        get_all(connection, player, PLAYER_INTERFACE),
        get_all(connection, player, ROOT_INTERFACE),
    );
    let player_properties = player_properties?;
    let root_properties = root_properties.unwrap_or_default();
    Ok(model_from(player, &root_properties, &player_properties))
}

async fn get_all(
    connection: &Connection,
    player: &str,
    interface: &str,
) -> Result<HashMap<String, OwnedVariant>, BackendError> {
    let proxy = Proxy::new_owned(
        connection.clone(),
        player.to_string(),
        MPRIS_PATH.to_string(),
        PROPERTIES_INTERFACE.to_string(),
    )
    .await
    .map_err(dbus_error)?;
    proxy
        .call("GetAll", &(interface,))
        .await
        .map_err(dbus_error)
}

/// Turns the MPRIS property maps into the shared model.
pub fn model_from(
    player: &str,
    root: &HashMap<String, OwnedVariant>,
    values: &HashMap<String, OwnedVariant>,
) -> MediaModel {
    let metadata = values
        .get("Metadata")
        .and_then(|value| HashMap::<String, OwnedVariant>::try_from(value.clone()).ok())
        .unwrap_or_default();

    MediaModel {
        player: Some(player.to_string()),
        identity: string(root, "Identity"),
        title: metadata_string(&metadata, "xesam:title"),
        artist: metadata_string(&metadata, "xesam:artist"),
        album: metadata_string(&metadata, "xesam:album"),
        art_url: metadata_string(&metadata, "mpris:artUrl"),
        track_id: metadata
            .get("mpris:trackid")
            .and_then(|value| OwnedObjectPath::try_from(value.clone()).ok())
            .map(|path| path.as_str().to_string())
            .unwrap_or_default(),
        status: PlaybackStatus::parse(&string(values, "PlaybackStatus")),
        position: duration(values, "Position"),
        length: metadata_duration(&metadata, "mpris:length"),
        can_previous: boolean(values, "CanGoPrevious"),
        can_next: boolean(values, "CanGoNext"),
        can_play: boolean(values, "CanPlay"),
        can_pause: boolean(values, "CanPause"),
        can_seek: boolean(values, "CanSeek"),
        volume: values
            .get("Volume")
            .and_then(|value| f64::try_from(value.clone()).ok())
            .unwrap_or(1.0),
    }
}

fn string(values: &HashMap<String, OwnedVariant>, key: &str) -> String {
    values
        .get(key)
        .and_then(|value| String::try_from(value.clone()).ok())
        .unwrap_or_default()
}

/// `xesam:artist` is a list, but some players send a single string anyway.
fn metadata_string(values: &HashMap<String, OwnedVariant>, key: &str) -> String {
    let Some(value) = values.get(key).cloned() else {
        return String::new();
    };
    if let Ok(list) = Vec::<String>::try_from(value.clone()) {
        return list.join(", ");
    }
    if let Ok(single) = String::try_from(value.clone()) {
        return single;
    }
    if let Ok(single) = <&str>::try_from(&value) {
        return single.to_string();
    }
    String::new()
}

fn duration(values: &HashMap<String, OwnedVariant>, key: &str) -> Duration {
    let micros = values
        .get(key)
        .and_then(|value| i64::try_from(value.clone()).ok())
        .unwrap_or(0);
    Duration::from_micros(micros.max(0) as u64)
}

fn metadata_duration(values: &HashMap<String, OwnedVariant>, key: &str) -> Option<Duration> {
    let micros = i64::try_from(values.get(key).cloned()?).ok()?;
    (micros > 0).then(|| Duration::from_micros(micros as u64))
}

fn boolean(values: &HashMap<String, OwnedVariant>, key: &str) -> bool {
    values
        .get(key)
        .and_then(|value| bool::try_from(value.clone()).ok())
        .unwrap_or(false)
}

fn is_mpris_path(message: &zbus::Message) -> bool {
    message
        .header()
        .path()
        .is_some_and(|path| path.as_str() == MPRIS_PATH)
}

fn dbus_error(error: zbus::Error) -> BackendError {
    BackendError::Unavailable(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value<T: Into<Variant<'static>>>(value: T) -> OwnedVariant {
        OwnedVariant::try_from(value.into()).unwrap()
    }

    fn player_values() -> HashMap<String, OwnedVariant> {
        let metadata = HashMap::from([
            ("xesam:title".to_string(), value("Midnight City")),
            (
                "xesam:artist".to_string(),
                value(vec!["M83".to_string(), "Guest".to_string()]),
            ),
            ("xesam:album".to_string(), value("Hurry Up")),
            ("mpris:artUrl".to_string(), value("file:///tmp/art.png")),
            ("mpris:length".to_string(), value(238_000_000i64)),
            (
                "mpris:trackid".to_string(),
                value(zbus::ObjectPath::try_from("/track/1").unwrap()),
            ),
        ]);

        HashMap::from([
            ("PlaybackStatus".to_string(), value("Playing")),
            ("Position".to_string(), value(84_000_000i64)),
            ("CanGoNext".to_string(), value(true)),
            ("CanGoPrevious".to_string(), value(true)),
            ("CanPlay".to_string(), value(true)),
            ("CanPause".to_string(), value(true)),
            ("CanSeek".to_string(), value(true)),
            ("Volume".to_string(), value(0.42f64)),
            ("Metadata".to_string(), value(metadata)),
        ])
    }

    #[test]
    fn all_player_properties_are_read() {
        let root = HashMap::from([("Identity".to_string(), value("Spotify"))]);
        let model = model_from("org.mpris.MediaPlayer2.spotify", &root, &player_values());

        assert_eq!(
            model.player.as_deref(),
            Some("org.mpris.MediaPlayer2.spotify")
        );
        assert_eq!(model.identity, "Spotify");
        assert_eq!(model.title, "Midnight City");
        assert_eq!(model.artist, "M83, Guest");
        assert_eq!(model.album, "Hurry Up");
        assert_eq!(model.track_id, "/track/1");
        assert_eq!(model.status, PlaybackStatus::Playing);
        assert_eq!(model.position, Duration::from_secs(84));
        assert_eq!(model.length, Some(Duration::from_secs(238)));
        assert_eq!(model.volume, 0.42);
        assert!(model.can_next && model.can_previous && model.can_seek);
    }

    #[test]
    fn missing_properties_use_neutral_values() {
        let model = model_from("player", &HashMap::new(), &HashMap::new());

        assert_eq!(model.title, "");
        assert_eq!(model.status, PlaybackStatus::Stopped);
        assert_eq!(model.length, None);
        assert_eq!(model.volume, 1.0);
        assert!(!model.can_next);
    }

    #[test]
    fn the_match_rules_are_valid() {
        let [names, properties, seeked] = match_rules().unwrap();
        assert!(names
            .to_string()
            .contains("arg0namespace='org.mpris.MediaPlayer2'"));
        assert!(properties
            .to_string()
            .contains("path='/org/mpris/MediaPlayer2'"));
        assert!(properties
            .to_string()
            .contains("arg0='org.mpris.MediaPlayer2.Player'"));
        assert!(seeked
            .to_string()
            .contains("path='/org/mpris/MediaPlayer2'"));
    }

    #[test]
    fn a_single_artist_string_is_accepted() {
        let metadata = HashMap::from([("xesam:artist".to_string(), value("Solo"))]);
        let values = HashMap::from([("Metadata".to_string(), value(metadata))]);

        assert_eq!(
            model_from("player", &HashMap::new(), &values).artist,
            "Solo"
        );
    }
}
