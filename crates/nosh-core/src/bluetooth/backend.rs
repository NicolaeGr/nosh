use std::sync::Arc;

use async_channel::Sender;
use async_trait::async_trait;
use tokio::sync::oneshot;

use crate::bluetooth::model::{BluetoothModel, PairingPrompt};
use crate::error::BackendError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BluetoothBackendEvent {
    /// The watch is subscribed. Sent once, before any other event, so the
    /// first read cannot miss a change.
    Ready,
    Changed,
}

#[derive(Debug)]
pub struct AgentRequest {
    pub prompt: PairingPrompt,
    pub answer: Option<oneshot::Sender<String>>,
}

#[async_trait]
pub trait BluetoothBackend: Send + Sync {
    fn name(&self) -> &'static str;

    async fn wait_available(&self) -> Result<(), BackendError>;

    async fn read(&self, nearby: bool) -> Result<BluetoothModel, BackendError>;

    async fn set_powered(&self, powered: bool) -> Result<(), BackendError>;

    async fn set_scanning(&self, scanning: bool) -> Result<(), BackendError>;

    async fn connect(&self, device: &str) -> Result<(), BackendError>;

    async fn disconnect(&self, device: &str) -> Result<(), BackendError>;

    async fn pair(&self, device: &str, requests: Sender<AgentRequest>) -> Result<(), BackendError>;

    async fn cancel_pairing(&self, device: &str) -> Result<(), BackendError>;

    async fn forget(&self, device: &str) -> Result<(), BackendError>;

    async fn watch(&self, events: Sender<BluetoothBackendEvent>) -> Result<(), BackendError>;
}

pub type BluetoothBackendRef = Arc<dyn BluetoothBackend>;
