//! The commands the UI sends to the core.
//!
//! Each service owns its command type, next to its model, and receives only
//! that type. This enum wraps them, so a command cannot reach the wrong
//! service.

use crate::audio::AudioCommand;
use crate::auth::AuthCommand;
use crate::bluetooth::BluetoothCommand;
use crate::brightness::BrightnessCommand;
use crate::idle_inhibit::IdleInhibitCommand;
use crate::kdeconnect::KdeConnectCommand;
use crate::media::MediaCommand;
use crate::menu::MenuCommand;
use crate::monitors::MonitorCommand;
use crate::network::NetworkCommand;
use crate::notifications::NotificationCommand;
use crate::panel_feed::PanelFeedCommand;
use crate::polkit::PolkitCommand;
use crate::power::PowerAction;
use crate::power_profiles::PowerProfileCommand;
use crate::session_lock::SessionLockCommand;
use crate::tray::TrayCommand;
use crate::workspaces::WorkspaceCommand;

/// User intent. Sending a command does not block the caller.
///
/// Every service command converts into this with `into()`, so callers can
/// pass `AudioCommand::SetVolume(0.5)` where a `Command` is expected.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    Workspaces(WorkspaceCommand),
    Monitors(MonitorCommand),
    Audio(AudioCommand),
    Brightness(BrightnessCommand),
    IdleInhibit(IdleInhibitCommand),
    PowerProfiles(PowerProfileCommand),
    Network(NetworkCommand),
    Bluetooth(BluetoothCommand),
    KdeConnect(KdeConnectCommand),
    Tray(TrayCommand),
    Media(MediaCommand),
    Menu(MenuCommand),
    Notifications(NotificationCommand),
    Auth(AuthCommand),
    Polkit(PolkitCommand),
    /// Run a session action after the UI has authenticated the user.
    Power(PowerAction),
    PanelFeed(PanelFeedCommand),
    /// The UI's lock state, for sleep handling and logind's `LockedHint`.
    SessionLock(SessionLockCommand),
}

macro_rules! from_service_command {
    ($($variant:ident($command:ty)),* $(,)?) => {
        $(
            impl From<$command> for Command {
                fn from(command: $command) -> Self {
                    Self::$variant(command)
                }
            }
        )*
    };
}

from_service_command!(
    Workspaces(WorkspaceCommand),
    Monitors(MonitorCommand),
    Audio(AudioCommand),
    Brightness(BrightnessCommand),
    IdleInhibit(IdleInhibitCommand),
    PowerProfiles(PowerProfileCommand),
    Network(NetworkCommand),
    Bluetooth(BluetoothCommand),
    KdeConnect(KdeConnectCommand),
    Tray(TrayCommand),
    Media(MediaCommand),
    Menu(MenuCommand),
    Notifications(NotificationCommand),
    Auth(AuthCommand),
    Polkit(PolkitCommand),
    Power(PowerAction),
    PanelFeed(PanelFeedCommand),
    SessionLock(SessionLockCommand),
);
