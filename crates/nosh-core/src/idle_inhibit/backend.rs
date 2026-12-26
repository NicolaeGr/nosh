use async_channel::Receiver;

use crate::error::BackendError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InhibitCommand {
    Set(bool),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InhibitBackendEvent {
    Connected { available: bool, active: bool },
    Availability(bool),
    ActiveChanged(bool),
    Lost(String),
}

pub trait InhibitSession: Send + Sync {
    /// Requests a new active state. A change is reported as
    /// [`InhibitBackendEvent::ActiveChanged`] once the request is queued for
    /// the compositor, which does not confirm it. A request that changes
    /// nothing, including an activation while the protocol is unavailable,
    /// sends no event. An error means the connection is gone.
    fn set_active(&self, active: bool) -> Result<(), BackendError>;

    fn events(&self) -> Receiver<InhibitBackendEvent>;
}

pub trait IdleInhibitBackend: Send + Sync {
    fn name(&self) -> &'static str;

    /// Connects and starts the inhibitor worker. `initial_active` is applied
    /// before the first [`InhibitBackendEvent::Connected`] event.
    fn connect(&self, initial_active: bool) -> Result<Box<dyn InhibitSession>, BackendError>;
}
