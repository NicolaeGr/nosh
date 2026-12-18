//! Phones and other devices over KDE Connect, through kdeconnectd.
//!
//! The shell does not speak the KDE Connect protocol. It shows what the daemon
//! knows, and starts the daemon only when the user asks.

pub mod backend;
pub mod dbus;
pub mod model;
pub mod service;

pub use backend::{KdeConnectBackend, KdeConnectBackendEvent, KdeConnectBackendRef, Presence};
pub use dbus::KdeConnectDbusBackend;
pub use model::{
    Cellular, DaemonState, DeviceBattery, DeviceKind, KdeConnectCommand, KdeConnectDevice,
    KdeConnectEvent, KdeConnectModel, LinkKind, PairState, Plugin,
};
pub use service::{KdeConnectService, KdeConnectServiceConfig};
