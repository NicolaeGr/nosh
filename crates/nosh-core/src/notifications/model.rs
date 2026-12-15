//! Notification payloads and standard hint helpers.

use std::collections::HashMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use zbus::OwnedVariant;

use crate::monitors::Corner;
use crate::monitors::MonitorPolicy;

pub const SERVER_NAME: &str = "nosh";
pub const SERVER_VENDOR: &str = "nosh";
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const SPEC_VERSION: &str = "1.2";

/// The capabilities returned by `GetCapabilities`. Only what the shell really
/// does: it plays no sounds and shows no images inside the body.
pub const CAPABILITIES: [&str; 7] = [
    "action-icons",
    "actions",
    "body",
    "body-hyperlinks",
    "body-markup",
    "icon-static",
    "persistence",
];

pub const HINT_IMAGE_DATA: &str = "image-data";
pub const HINT_IMAGE_DATA_LEGACY: &str = "image_data";
pub const HINT_IMAGE_PATH_LEGACY: &str = "image_path";
pub const HINT_ICON_DATA: &str = "icon_data";
pub const HINT_IMAGE_PATH: &str = "image-path";
pub const HINT_ACTION_ICONS: &str = "action-icons";
pub const HINT_RESIDENT: &str = "resident";
pub const HINT_TRANSIENT: &str = "transient";
pub const HINT_URGENCY: &str = "urgency";

/// The hints the store keeps. The rest are dropped on arrival, so a client
/// cannot grow the state file with payloads nothing reads.
pub const STORED_HINTS: [&str; 5] = [
    HINT_IMAGE_PATH,
    HINT_ACTION_ICONS,
    HINT_RESIDENT,
    HINT_TRANSIENT,
    HINT_URGENCY,
];

/// The action id freedesktop clients use to dismiss a notification.
pub const ACTION_DISMISS: &str = "dismiss";
/// The action id freedesktop clients use to expire a notification.
pub const ACTION_EXPIRE: &str = "expire";

const MAX_LABEL_CHARS: usize = 256;
const MAX_BODY_BYTES: usize = 64 * 1024;
const MAX_ACTIONS: usize = 16;

/// One notification held by the store.
#[derive(Debug, Clone, PartialEq)]
pub struct Notification {
    pub id: u32,
    pub app_name: String,
    pub app_icon: String,
    pub summary: String,
    pub body: String,
    pub actions: Vec<NotificationAction>,
    pub hints: HashMap<String, OwnedVariant>,
    /// Milliseconds. `0` means never, and `-1` the server default.
    pub expire_timeout: i32,
    /// Unix seconds.
    pub time: i64,
}

impl Notification {
    pub fn action(&self, id: &str) -> Option<&NotificationAction> {
        self.actions.iter().find(|action| action.id == id)
    }

    pub fn has_default_action(&self) -> bool {
        self.action("default").is_some()
    }

    pub fn urgency(&self) -> Urgency {
        Urgency::from_hints(&self.hints)
    }

    pub fn is_transient(&self) -> bool {
        hint_bool(&self.hints, HINT_TRANSIENT).unwrap_or(false)
    }

    pub fn is_resident(&self) -> bool {
        hint_bool(&self.hints, HINT_RESIDENT).unwrap_or(false)
    }

    pub fn image_path(&self) -> Option<String> {
        hint_string(&self.hints, HINT_IMAGE_PATH).filter(|path| !path.is_empty())
    }

    pub fn action_icons(&self) -> bool {
        hint_bool(&self.hints, HINT_ACTION_ICONS).unwrap_or(false)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationAction {
    pub id: String,
    pub label: String,
}

/// The reason reported in `NotificationClosed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum ClosedReason {
    Expired = 1,
    DismissedByUser = 2,
    Closed = 3,
    Undefined = 4,
}

impl ClosedReason {
    pub const fn as_u32(self) -> u32 {
        self as u32
    }

    pub const fn from_u32(value: u32) -> Self {
        match value {
            1 => Self::Expired,
            2 => Self::DismissedByUser,
            3 => Self::Closed,
            _ => Self::Undefined,
        }
    }
}

/// The urgency hint. A missing or invalid hint is normal urgency.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Urgency {
    Low,
    #[default]
    Normal,
    Critical,
}

impl Urgency {
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Low => 0,
            Self::Normal => 1,
            Self::Critical => 2,
        }
    }

    pub fn from_hints(hints: &HashMap<String, OwnedVariant>) -> Self {
        match hint_u8(hints, HINT_URGENCY) {
            Some(0) => Self::Low,
            Some(2) => Self::Critical,
            _ => Self::Normal,
        }
    }
}

/// The settings the daemon and the UI read.
#[derive(Debug, Clone, PartialEq)]
pub struct NotificationSettings {
    pub dont_disturb: bool,
    /// How long a popup stays when its application leaves that to the server.
    pub default_timeout: Duration,
    pub max_visible: usize,
    pub position: Corner,
    pub monitor_policy: MonitorPolicy,
}

impl Default for NotificationSettings {
    fn default() -> Self {
        Self {
            dont_disturb: false,
            default_timeout: Duration::from_secs(5),
            max_visible: 3,
            position: Corner::TopRight,
            monitor_policy: MonitorPolicy::Farthest,
        }
    }
}

impl NotificationSettings {
    /// How long the notification may stay once its popup is shown. `None`
    /// means until someone closes it. A critical notification that asks for no
    /// timeout of its own also stays.
    pub fn timeout_for(&self, notification: &Notification) -> Option<Duration> {
        match notification.expire_timeout {
            0 => None,
            timeout if timeout > 0 => Some(Duration::from_millis(timeout as u64)),
            _ if notification.urgency() == Urgency::Critical => None,
            _ => Some(self.default_timeout),
        }
    }
}

/// The notification state shipped to the UI.
#[derive(Debug, Clone, PartialEq)]
pub struct NotificationModel {
    /// The notifications that are still open, oldest first.
    pub notifications: Vec<Notification>,
    /// The expired ones, newest first.
    pub history: Vec<Notification>,
    pub settings: NotificationSettings,
}

/// Builds actions from the flat `id, label, id, label` array. A trailing
/// unmatched id is ignored.
pub fn parse_actions(raw: &[String]) -> Vec<NotificationAction> {
    raw.chunks_exact(2)
        .filter(|pair| !pair[0].is_empty())
        .take(MAX_ACTIONS)
        .map(|pair| NotificationAction {
            id: pair[0].clone(),
            label: sanitize_label(&pair[1]),
        })
        .collect()
}

/// Strips control characters and caps the length of a single-line field.
pub fn sanitize_label(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let trimmed = cleaned.trim();
    trimmed.chars().take(MAX_LABEL_CHARS).collect()
}

/// Removes NULs and most control characters. Newlines and tabs survive because
/// the body is markup.
pub fn sanitize_body(value: &str) -> String {
    let mut out = String::with_capacity(value.len().min(MAX_BODY_BYTES));
    for ch in value.chars() {
        if ch == '\0' || (ch.is_control() && ch != '\n' && ch != '\r' && ch != '\t') {
            continue;
        }
        let len = ch.len_utf8();
        if out.len() + len > MAX_BODY_BYTES {
            break;
        }
        out.push(ch);
    }
    out
}

pub fn hint_bool(hints: &HashMap<String, OwnedVariant>, key: &str) -> Option<bool> {
    hints.get(key).and_then(|value| bool::try_from(value).ok())
}

pub fn hint_u8(hints: &HashMap<String, OwnedVariant>, key: &str) -> Option<u8> {
    let value = hints.get(key)?;
    if let Ok(value) = u8::try_from(value) {
        return Some(value);
    }
    if let Ok(value) = i32::try_from(value) {
        return Some(value.clamp(0, 255) as u8);
    }
    if let Ok(value) = u32::try_from(value) {
        return Some(value.min(255) as u8);
    }
    if let Ok(value) = i64::try_from(value) {
        return Some(value.clamp(0, 255) as u8);
    }
    if let Ok(value) = u64::try_from(value) {
        return Some(value.min(255) as u8);
    }
    None
}

pub fn hint_string(hints: &HashMap<String, OwnedVariant>, key: &str) -> Option<String> {
    let value = hints.get(key)?;
    String::try_from(value.clone()).ok()
}

/// A command for the notification service.
///
/// The service owns every timeout, but only the UI knows when a popup is on
/// screen. A timeout therefore starts with [`Self::StartTimeout`], so a
/// notification that waits behind others does not expire unseen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotificationCommand {
    /// The user closed the notification.
    Dismiss(u32),
    /// The popup is on screen. Starts the timeout, or continues a paused one.
    StartTimeout(u32),
    /// Popups are held back, by do not disturb or the lock screen. Starts the
    /// timeout of every open notification, since none may get its popup.
    StartAllTimeouts,
    /// The pointer is over the popup. Stops the timeout where it is.
    PauseTimeout(u32),
    Invoke {
        id: u32,
        action: String,
        /// An xdg-activation token that lets the application raise its window.
        activation_token: Option<String>,
    },
    /// Removes one expired notification from the history.
    Forget(u32),
    /// Dismisses every open notification and empties the history.
    ClearAll,
    SetDnd(bool),
}

/// The notification daemon and store.
#[derive(Debug, Clone, PartialEq)]
pub enum NotificationEvent {
    /// Fresh state after startup or a reconnect.
    Snapshot(NotificationModel),
    /// A notification was stored. `suppress_popup` is true under DND.
    Received {
        notification: Notification,
        replaced: bool,
        suppress_popup: bool,
    },
    /// A notification is no longer open. An expired one that goes into the
    /// history is announced with `Archived` first.
    Closed {
        id: u32,
        reason: ClosedReason,
    },
    /// An expired notification was put at the front of the history.
    Archived(Notification),
    /// A notification left the history.
    Forgotten(u32),
    HistoryCleared,
    /// An action was invoked from this shell.
    Invoked {
        id: u32,
        action: String,
    },
    DndChanged {
        enabled: bool,
    },
    Unavailable,
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::Variant;

    fn value<T: Into<Variant<'static>>>(value: T) -> OwnedVariant {
        OwnedVariant::try_from(value.into()).unwrap()
    }

    #[test]
    fn actions_are_built_from_pairs() {
        let raw = vec![
            "default".to_string(),
            "Open".to_string(),
            "reply".to_string(),
            "Reply".to_string(),
        ];

        assert_eq!(
            parse_actions(&raw),
            vec![
                NotificationAction {
                    id: "default".to_string(),
                    label: "Open".to_string(),
                },
                NotificationAction {
                    id: "reply".to_string(),
                    label: "Reply".to_string(),
                },
            ]
        );
    }

    #[test]
    fn a_trailing_action_id_is_ignored() {
        let raw = vec![
            "default".to_string(),
            "Open".to_string(),
            "orphan".to_string(),
        ];

        assert_eq!(parse_actions(&raw).len(), 1);
    }

    #[test]
    fn empty_action_ids_are_dropped() {
        let raw = vec![String::new(), "Open".to_string()];
        assert!(parse_actions(&raw).is_empty());
    }

    fn notification(expire_timeout: i32, urgency: u8) -> Notification {
        Notification {
            id: 1,
            app_name: "Mail".to_string(),
            app_icon: String::new(),
            summary: "New mail".to_string(),
            body: String::new(),
            actions: Vec::new(),
            hints: HashMap::from([(HINT_URGENCY.to_string(), value(urgency))]),
            expire_timeout,
            time: 0,
        }
    }

    #[test]
    fn zero_never_expires_and_minus_one_is_the_default() {
        let settings = NotificationSettings {
            default_timeout: Duration::from_secs(8),
            ..NotificationSettings::default()
        };
        let timeout = |expire, urgency| settings.timeout_for(&notification(expire, urgency));

        assert_eq!(timeout(500, 1), Some(Duration::from_millis(500)));
        assert_eq!(timeout(0, 1), None);
        assert_eq!(timeout(-1, 1), Some(Duration::from_secs(8)));
        assert_eq!(timeout(-1, 2), None);
        assert_eq!(timeout(500, 2), Some(Duration::from_millis(500)));
    }

    #[test]
    fn closed_reasons_round_trip() {
        for reason in [
            ClosedReason::Expired,
            ClosedReason::DismissedByUser,
            ClosedReason::Closed,
            ClosedReason::Undefined,
        ] {
            assert_eq!(ClosedReason::from_u32(reason.as_u32()), reason);
        }
        assert_eq!(ClosedReason::from_u32(99), ClosedReason::Undefined);
    }

    #[test]
    fn hints_are_read_with_their_standard_types() {
        let mut notification = notification(-1, 2);
        notification
            .hints
            .insert(HINT_TRANSIENT.to_string(), value(true));
        notification
            .hints
            .insert(HINT_RESIDENT.to_string(), value(false));

        assert_eq!(notification.urgency(), Urgency::Critical);
        assert!(notification.is_transient());
        assert!(!notification.is_resident());
    }

    #[test]
    fn integer_urgency_is_accepted() {
        let mut hints = HashMap::new();
        hints.insert(HINT_URGENCY.to_string(), value(0i32));
        assert_eq!(Urgency::from_hints(&hints), Urgency::Low);

        hints.insert(HINT_URGENCY.to_string(), value(7i32));
        assert_eq!(Urgency::from_hints(&hints), Urgency::Normal);
    }

    #[test]
    fn labels_lose_control_characters_and_limits() {
        assert_eq!(sanitize_label("  hello\nworld  "), "hello world");
        let long = "x".repeat(MAX_LABEL_CHARS + 20);
        assert_eq!(sanitize_label(&long).chars().count(), MAX_LABEL_CHARS);
    }

    #[test]
    fn bodies_keep_markup_and_newlines() {
        assert_eq!(
            sanitize_body("hello\u{0} <b>world</b>\nnext"),
            "hello <b>world</b>\nnext"
        );
    }
}
