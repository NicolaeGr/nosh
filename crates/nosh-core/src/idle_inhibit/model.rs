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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleInhibitCommand {
    Set(bool),
    Toggle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleInhibitEvent {
    Snapshot { available: bool, active: bool },
    Changed { active: bool },
    Unavailable,
}
