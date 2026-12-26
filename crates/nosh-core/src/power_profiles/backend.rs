use std::sync::Arc;

use async_channel::Sender;
use async_trait::async_trait;

use crate::error::BackendError;
use crate::power_profiles::model::PowerProfile;
use crate::power_profiles::model::PowerProfilesModel;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PowerProfilesBackendEvent {
    /// The watch is subscribed to changes. Sent once, before any other event,
    /// so the service reads its first snapshot without a gap in which a change
    /// could be lost.
    Ready,
    Changed,
    Reconnected,
}

#[async_trait]
pub trait PowerProfilesBackend: Send + Sync {
    fn name(&self) -> &'static str;

    async fn probe(&self) -> Result<(), BackendError>;

    async fn read(&self) -> Result<PowerProfilesModel, BackendError>;

    async fn set(&self, profile: &PowerProfile) -> Result<(), BackendError>;

    async fn watch(&self, events: Sender<PowerProfilesBackendEvent>) -> Result<(), BackendError>;
}

pub type PowerProfilesBackendRef = Arc<dyn PowerProfilesBackend>;
