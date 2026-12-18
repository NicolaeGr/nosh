//! The events the core sends to the UI.
//!
//! Each service owns its event type, next to its model, and sends it through
//! an [`Emitter`] for that type, which cannot send another service's events.
//! [`Event`] wraps them on the one channel the UI reads.

use std::fmt;
use std::marker::PhantomData;

use async_channel::Sender;

use crate::audio::AudioEvent;
use crate::auth::AuthEvent;
use crate::battery::BatteryEvent;
use crate::bluetooth::BluetoothEvent;
use crate::brightness::BrightnessEvent;
use crate::idle_inhibit::IdleInhibitEvent;
use crate::kdeconnect::KdeConnectEvent;
use crate::media::MediaEvent;
use crate::menu::MenuEvent;
use crate::monitors::MonitorEvent;
use crate::network::NetworkEvent;
use crate::notifications::NotificationEvent;
use crate::panel_feed::PanelFeedEvent;
use crate::polkit::PolkitEvent;
use crate::power::PowerEvent;
use crate::power_profiles::PowerProfilesEvent;
use crate::session_lock::SessionLockEvent;
use crate::stats::SystemStatsEvent;
use crate::tray::TrayEvent;
use crate::workspaces::WorkspaceEvent;

/// Every service publishes state through this enum.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum Event {
    Workspaces(WorkspaceEvent),
    Monitors(MonitorEvent),
    Audio(AudioEvent),
    Brightness(BrightnessEvent),
    Battery(BatteryEvent),
    SystemStats(SystemStatsEvent),
    PanelFeed(PanelFeedEvent),
    IdleInhibit(IdleInhibitEvent),
    PowerProfiles(PowerProfilesEvent),
    Network(NetworkEvent),
    Bluetooth(BluetoothEvent),
    KdeConnect(KdeConnectEvent),
    Tray(TrayEvent),
    Media(MediaEvent),
    Notifications(NotificationEvent),
    Auth(AuthEvent),
    Polkit(PolkitEvent),
    Power(PowerEvent),
    SessionLock(SessionLockEvent),
    Menu(MenuEvent),
}

macro_rules! from_service_event {
    ($($variant:ident($event:ty)),* $(,)?) => {
        $(
            impl From<$event> for Event {
                fn from(event: $event) -> Self {
                    Self::$variant(event)
                }
            }
        )*
    };
}

from_service_event!(
    Workspaces(WorkspaceEvent),
    Monitors(MonitorEvent),
    Audio(AudioEvent),
    Brightness(BrightnessEvent),
    Battery(BatteryEvent),
    SystemStats(SystemStatsEvent),
    PanelFeed(PanelFeedEvent),
    IdleInhibit(IdleInhibitEvent),
    PowerProfiles(PowerProfilesEvent),
    Network(NetworkEvent),
    Bluetooth(BluetoothEvent),
    KdeConnect(KdeConnectEvent),
    Tray(TrayEvent),
    Media(MediaEvent),
    Notifications(NotificationEvent),
    Auth(AuthEvent),
    Polkit(PolkitEvent),
    Power(PowerEvent),
    SessionLock(SessionLockEvent),
    Menu(MenuEvent),
);

/// A service's handle on the event channel. It takes only that service's
/// events and wraps each in [`Event`] on the way out.
pub struct Emitter<E> {
    sender: Sender<Event>,
    event: PhantomData<fn(E)>,
}

impl<E> Clone for Emitter<E> {
    fn clone(&self) -> Self {
        Self {
            sender: self.sender.clone(),
            event: PhantomData,
        }
    }
}

impl<E> fmt::Debug for Emitter<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Emitter").finish_non_exhaustive()
    }
}

impl<E> From<Sender<Event>> for Emitter<E> {
    fn from(sender: Sender<Event>) -> Self {
        Self {
            sender,
            event: PhantomData,
        }
    }
}

/// The UI stopped reading events, so the shell is shutting down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventsClosed;

impl fmt::Display for EventsClosed {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("the event channel is closed")
    }
}

impl std::error::Error for EventsClosed {}

impl<E> Emitter<E> {
    pub fn is_closed(&self) -> bool {
        self.sender.is_closed()
    }

    /// Waits until the channel is closed.
    pub async fn closed(&self) {
        self.sender.closed().await;
    }
}

impl<E: Into<Event>> Emitter<E> {
    pub async fn send(&self, event: E) -> Result<(), EventsClosed> {
        self.sender
            .send(event.into())
            .await
            .map_err(|_| EventsClosed)
    }

    /// Sends without waiting. The channel is unbounded, so this fails only
    /// once it is closed.
    pub fn try_send(&self, event: E) -> Result<(), EventsClosed> {
        self.sender.try_send(event.into()).map_err(|_| EventsClosed)
    }
}
