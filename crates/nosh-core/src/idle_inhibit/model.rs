/// The idle inhibitor state published to the UI.
///
/// `available` is true only while the compositor advertises
/// `zwp_idle_inhibit_manager_v1` and the inhibitor surface exists. `active` is
/// true only while an inhibitor is attached to that surface.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IdleInhibitState {
    pub available: bool,
    pub active: bool,
}

impl IdleInhibitState {
    pub fn new(available: bool, active: bool) -> Self {
        Self { available, active }
    }
}

/// A command for the idle inhibitor service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleInhibitCommand {
    Set(bool),
    Toggle,
}

/// The idle inhibitor state.
///
/// This feature prevents the compositor from going idle. It is not an idle
/// notifier and has no idle or resumed events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleInhibitEvent {
    /// Fresh state after startup, a reconnect, or the protocol appearing.
    Snapshot { available: bool, active: bool },
    /// The compositor accepted a new inhibitor state.
    Changed { active: bool },
    /// The protocol is missing or the connection is down. The state is inactive.
    Unavailable,
}
