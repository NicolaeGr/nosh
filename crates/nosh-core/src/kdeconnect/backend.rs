//! One implementation of KDE Connect reading and writing.
//!
//! kdeconnectd is the only backend. The trait keeps the service testable
//! without a session bus and without a phone.

use std::sync::Arc;

use async_channel::Sender;
use async_trait::async_trait;

use crate::error::BackendError;
use crate::kdeconnect::model::{KdeConnectModel, Plugin};

/// A change reported by a running backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KdeConnectBackendEvent {
    /// The watch is subscribed. Sent once, before any other event, so the
    /// first read cannot miss a change.
    Ready,
    /// Something the model shows changed. Read again.
    Changed,
    /// A battery report, which needs no read.
    Battery {
        device: String,
        charge: i32,
        charging: bool,
    },
    /// A mobile network report, which needs no read.
    Cellular {
        device: String,
        network: String,
        strength: i32,
    },
    /// The daemon's message is translated and ready to show.
    PairingFailed { device: String, message: String },
}

/// Whether the daemon runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Presence {
    Running,
    /// D-Bus can start it.
    Installed,
    Missing,
}

/// Errors from user actions carry a message that is ready to show.
#[async_trait]
pub trait KdeConnectBackend: Send + Sync {
    fn name(&self) -> &'static str;

    /// Asks the bus, which does not start the daemon.
    async fn presence(&self) -> Result<Presence, BackendError>;

    /// Waits until the daemon runs, without polling and without starting it.
    async fn wait_running(&self) -> Result<(), BackendError>;

    /// Asks the bus to read its configuration and service files again, so it
    /// finds a daemon installed after it started.
    async fn reload(&self) -> Result<(), BackendError>;

    /// Starts the daemon through D-Bus activation.
    async fn start(&self) -> Result<(), BackendError>;

    /// `nearby` includes devices in reach that are not paired.
    async fn read(&self, nearby: bool) -> Result<KdeConnectModel, BackendError>;

    async fn discover(&self) -> Result<(), BackendError>;

    async fn request_pairing(&self, device: &str) -> Result<(), BackendError>;

    async fn accept_pairing(&self, device: &str) -> Result<(), BackendError>;

    async fn cancel_pairing(&self, device: &str) -> Result<(), BackendError>;

    async fn unpair(&self, device: &str) -> Result<(), BackendError>;

    async fn ring(&self, device: &str) -> Result<(), BackendError>;

    async fn send_clipboard(&self, device: &str) -> Result<(), BackendError>;

    /// Mounts the device's files and returns the local path. Takes seconds.
    async fn mount(&self, device: &str) -> Result<String, BackendError>;

    async fn set_plugin(
        &self,
        device: &str,
        plugin: Plugin,
        enabled: bool,
    ) -> Result<(), BackendError>;

    /// Runs until the daemon leaves the bus or the receiver closes.
    async fn watch(&self, events: Sender<KdeConnectBackendEvent>) -> Result<(), BackendError>;
}

pub type KdeConnectBackendRef = Arc<dyn KdeConnectBackend>;
