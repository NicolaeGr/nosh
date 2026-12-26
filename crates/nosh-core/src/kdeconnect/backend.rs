use std::sync::Arc;

use async_channel::Sender;
use async_trait::async_trait;

use crate::error::BackendError;
use crate::kdeconnect::model::{KdeConnectModel, Plugin};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KdeConnectBackendEvent {
    /// The watch is subscribed. Sent once, before any other event, so the
    /// first read cannot miss a change.
    Ready,
    Changed,
    Battery {
        device: String,
        charge: i32,
        charging: bool,
    },
    Cellular {
        device: String,
        network: String,
        strength: i32,
    },
    PairingFailed {
        device: String,
        message: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Presence {
    Running,
    Installed,
    Missing,
}

#[async_trait]
pub trait KdeConnectBackend: Send + Sync {
    fn name(&self) -> &'static str;

    /// Asks the bus, which does not start the daemon.
    async fn presence(&self) -> Result<Presence, BackendError>;

    async fn wait_running(&self) -> Result<(), BackendError>;

    async fn reload(&self) -> Result<(), BackendError>;

    async fn start(&self) -> Result<(), BackendError>;

    async fn read(&self, nearby: bool) -> Result<KdeConnectModel, BackendError>;

    async fn discover(&self) -> Result<(), BackendError>;

    async fn request_pairing(&self, device: &str) -> Result<(), BackendError>;

    async fn accept_pairing(&self, device: &str) -> Result<(), BackendError>;

    async fn cancel_pairing(&self, device: &str) -> Result<(), BackendError>;

    async fn unpair(&self, device: &str) -> Result<(), BackendError>;

    async fn ring(&self, device: &str) -> Result<(), BackendError>;

    async fn send_clipboard(&self, device: &str) -> Result<(), BackendError>;

    async fn mount(&self, device: &str) -> Result<String, BackendError>;

    async fn set_plugin(
        &self,
        device: &str,
        plugin: Plugin,
        enabled: bool,
    ) -> Result<(), BackendError>;

    async fn watch(&self, events: Sender<KdeConnectBackendEvent>) -> Result<(), BackendError>;
}

pub type KdeConnectBackendRef = Arc<dyn KdeConnectBackend>;
