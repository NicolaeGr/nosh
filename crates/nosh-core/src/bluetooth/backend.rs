//! One implementation of Bluetooth reading and writing.
//!
//! BlueZ is the only backend. The trait keeps the service testable without a
//! system bus and without a radio.

use std::sync::Arc;

use async_channel::Sender;
use async_trait::async_trait;
use tokio::sync::oneshot;

use crate::bluetooth::model::{BluetoothModel, PairingPrompt};
use crate::error::BackendError;

/// A change reported by a running backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BluetoothBackendEvent {
    /// The watch is subscribed. Sent once, before any other event, so the
    /// first read cannot miss a change.
    Ready,
    Changed,
}

/// A question from the device being paired.
#[derive(Debug)]
pub struct AgentRequest {
    pub prompt: PairingPrompt,
    /// Takes the code, which only a request to enter one reads. Dropping it
    /// refuses the pairing.
    pub answer: Option<oneshot::Sender<String>>,
}

/// Errors from user actions carry a message that is ready to show.
#[async_trait]
pub trait BluetoothBackend: Send + Sync {
    fn name(&self) -> &'static str;

    /// Waits until the daemon runs, without polling for it.
    async fn wait_available(&self) -> Result<(), BackendError>;

    /// `nearby` includes devices that a scan found and that are not paired.
    async fn read(&self, nearby: bool) -> Result<BluetoothModel, BackendError>;

    async fn set_powered(&self, powered: bool) -> Result<(), BackendError>;

    async fn set_scanning(&self, scanning: bool) -> Result<(), BackendError>;

    async fn connect(&self, device: &str) -> Result<(), BackendError>;

    /// Also ends a connection attempt that is still running.
    async fn disconnect(&self, device: &str) -> Result<(), BackendError>;

    /// Pairs, trusts and connects the device. One pairing runs at a time.
    async fn pair(&self, device: &str, requests: Sender<AgentRequest>) -> Result<(), BackendError>;

    async fn cancel_pairing(&self, device: &str) -> Result<(), BackendError>;

    async fn forget(&self, device: &str) -> Result<(), BackendError>;

    /// Runs until the daemon leaves the bus or the receiver closes.
    async fn watch(&self, events: Sender<BluetoothBackendEvent>) -> Result<(), BackendError>;
}

pub type BluetoothBackendRef = Arc<dyn BluetoothBackend>;
