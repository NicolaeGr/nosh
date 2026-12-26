use std::sync::Arc;

use async_channel::Sender;

use crate::error::BackendError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionLockSignal {
    Lock,
    Unlock,
    PrepareForSleep(bool),
}

pub type SleepInhibitor = Box<dyn Send + Sync>;

#[async_trait::async_trait]
pub trait SessionLockBackend: Send + Sync {
    fn name(&self) -> &'static str;

    async fn probe(&self) -> Result<(), BackendError>;

    /// Forwards signals until the receiver closes or the connection fails.
    /// The signal subscriptions exist before this returns its first signal.
    async fn watch(&self, signals: Sender<SessionLockSignal>) -> Result<(), BackendError>;

    async fn inhibit_sleep(&self) -> Result<SleepInhibitor, BackendError>;

    async fn set_locked_hint(&self, locked: bool) -> Result<(), BackendError>;
}

pub type SessionLockBackendRef = Arc<dyn SessionLockBackend>;
