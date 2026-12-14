//! What the session lock service reports.

/// A session lock request from logind.
///
/// The signal is a request, not a report about the shell's own lock state.
/// The UI decides whether a lock is already active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionLockEvent {
    /// logind passed on a lock request, for example `loginctl lock-session`.
    Lock,
    /// logind passed on an unlock request.
    Unlock,
    /// logind is missing or the session object cannot be watched.
    Unavailable,
}
