//! What the session lock service reports, and what the UI tells it.

/// A session lock request from logind.
///
/// The signal is a request, not a report about the shell's own lock state.
/// The UI decides whether a lock is already active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionLockEvent {
    /// logind passed on a lock request, for example `loginctl lock-session`,
    /// or the system is about to sleep. The UI answers with
    /// [`SessionLockCommand::Locked`] once the lock surface is up, also when it
    /// was already locked.
    Lock,
    /// logind passed on an unlock request.
    Unlock,
    /// logind is missing or the session object cannot be watched.
    Unavailable,
}

/// The UI's lock state, reported back to the service.
///
/// The service needs it to let a pending suspend continue once the screen is
/// locked, and to keep logind's `LockedHint` true while the lock lasts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionLockCommand {
    /// The compositor confirmed the lock.
    Locked,
    /// The session was unlocked, or the lock failed.
    Unlocked,
}
