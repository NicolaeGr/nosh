//! One implementation of the logind session lock watch.
//!
//! The trait keeps the service testable without a system bus.

use std::sync::Arc;

use async_channel::Sender;

use crate::error::BackendError;

/// A signal from logind that the service acts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionLockSignal {
    /// `Lock` on the caller's session object.
    Lock,
    /// `Unlock` on the caller's session object.
    Unlock,
    /// `PrepareForSleep` on the manager: true before sleep, false after it.
    PrepareForSleep(bool),
}

/// A held logind inhibitor. Dropping it releases the lock.
pub type SleepInhibitor = Box<dyn Send + Sync>;

/// A source of logind lock requests.
#[async_trait::async_trait]
pub trait SessionLockBackend: Send + Sync {
    fn name(&self) -> &'static str;

    /// Checks that the caller's session object can be resolved.
    async fn probe(&self) -> Result<(), BackendError>;

    /// Forwards signals until the receiver closes or the connection fails.
    /// The signal subscriptions exist before this returns its first signal.
    async fn watch(&self, signals: Sender<SessionLockSignal>) -> Result<(), BackendError>;

    /// Takes a `delay` inhibitor on sleep, so the screen can lock first.
    async fn inhibit_sleep(&self) -> Result<SleepInhibitor, BackendError>;

    /// Sets logind's `LockedHint` on the caller's session.
    async fn set_locked_hint(&self, locked: bool) -> Result<(), BackendError>;
}

pub type SessionLockBackendRef = Arc<dyn SessionLockBackend>;
