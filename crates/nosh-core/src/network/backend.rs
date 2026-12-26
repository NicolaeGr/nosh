use std::sync::Arc;

use async_channel::Sender;
use async_trait::async_trait;

use crate::error::BackendError;
use crate::network::model::{ActivationFailure, NetworkModel, SecurityType};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkBackendEvent {
    Changed,
    Reconnected,
    ScanFinished,
    ActivationFailed(ActivationFailure),
}

#[async_trait]
pub trait NetworkBackend: Send + Sync {
    fn name(&self) -> &'static str;

    async fn probe(&self) -> Result<(), BackendError>;

    async fn read(&self, details: bool) -> Result<NetworkModel, BackendError>;

    async fn set_wifi_enabled(&self, enabled: bool) -> Result<(), BackendError>;

    async fn scan_wifi(&self) -> Result<(), BackendError>;

    async fn activate_wifi(
        &self,
        ssid: &[u8],
        password: Option<&str>,
        security: Option<SecurityType>,
    ) -> Result<(), BackendError>;

    async fn deactivate_wifi(&self) -> Result<(), BackendError>;

    async fn forget_wifi(&self, ssid: &[u8]) -> Result<(), BackendError>;

    async fn set_wired_enabled(&self, interface: &str, enabled: bool) -> Result<(), BackendError>;

    async fn activate_vpn(&self, uuid: &str) -> Result<(), BackendError>;

    async fn deactivate_vpn(&self, uuid: &str) -> Result<(), BackendError>;

    async fn set_airplane_mode(&self, enabled: bool) -> Result<(), BackendError>;

    async fn watch(&self, events: Sender<NetworkBackendEvent>) -> Result<(), BackendError>;
}

pub type NetworkBackendRef = Arc<dyn NetworkBackend>;
