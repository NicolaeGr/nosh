//! Lock requests from logind, and locking before sleep.
//!
//! The shell owns the lock surface, so this module forwards the `Lock` and
//! `Unlock` signals of the caller's session and does not lock anything itself.
//! It also holds a logind `delay` inhibitor on sleep: before a suspend it asks
//! the UI to lock and lets the suspend continue once the UI reports the lock,
//! so the desktop is never shown unlocked after resume.

pub mod backend;
pub mod logind;
pub mod marker;
pub mod model;
pub mod service;

pub use backend::{SessionLockBackend, SessionLockBackendRef, SessionLockSignal, SleepInhibitor};
pub use logind::LogindSessionLockBackend;
pub use marker::{LockMarker, LOCK_MARKER_FILE};
pub use model::{SessionLockCommand, SessionLockEvent};
pub use service::SessionLockService;
