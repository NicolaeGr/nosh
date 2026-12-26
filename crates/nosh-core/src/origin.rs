#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChangeOrigin {
    User,
    External,
    Restore,
    Automatic,
}
