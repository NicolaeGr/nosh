//! The notifications the centre panel lists.
//!
//! This mirrors the core: the open notifications, including those that came
//! in under do not disturb or the lock screen, and then the expired ones.

use std::cell::RefCell;

use nosh_core::{Notification, NotificationEvent};

#[derive(Default)]
pub struct NotificationHistory {
    /// Newest first.
    open: RefCell<Vec<Notification>>,
    /// Newest first.
    expired: RefCell<Vec<Notification>>,
}

impl NotificationHistory {
    pub fn new() -> Self {
        Self::default()
    }

    /// Follows a core event and returns whether the list changed.
    pub fn apply(&self, event: &NotificationEvent) -> bool {
        let mut open = self.open.borrow_mut();
        let mut expired = self.expired.borrow_mut();
        match event {
            NotificationEvent::Snapshot(model) => {
                *open = model.notifications.iter().rev().cloned().collect();
                *expired = model.history.clone();
            }
            NotificationEvent::Received { notification, .. } => {
                match open.iter_mut().find(|entry| entry.id == notification.id) {
                    Some(entry) => *entry = notification.clone(),
                    None => open.insert(0, notification.clone()),
                }
            }
            NotificationEvent::Archived(notification) => {
                open.retain(|entry| entry.id != notification.id);
                expired.retain(|entry| entry.id != notification.id);
                expired.insert(0, notification.clone());
                expired.truncate(nosh_core::notifications::store::MAX_HISTORY);
            }
            NotificationEvent::Closed { id, .. } => {
                let before = open.len();
                open.retain(|entry| entry.id != *id);
                return open.len() != before;
            }
            NotificationEvent::Forgotten(id) => expired.retain(|entry| entry.id != *id),
            NotificationEvent::HistoryCleared => expired.clear(),
            NotificationEvent::Invoked { .. }
            | NotificationEvent::DndChanged { .. }
            | NotificationEvent::Unavailable => return false,
        }
        true
    }

    /// Every listed notification, newest first within the open and then the
    /// expired ones.
    pub fn entries(&self) -> Vec<Notification> {
        let mut entries = self.open.borrow().clone();
        entries.extend(self.expired.borrow().iter().cloned());
        entries
    }

    pub fn is_open(&self, id: u32) -> bool {
        self.open.borrow().iter().any(|entry| entry.id == id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nosh_core::ClosedReason;

    fn notification(id: u32) -> Notification {
        Notification {
            id,
            app_name: "app".to_string(),
            app_icon: String::new(),
            summary: format!("summary {id}"),
            body: String::new(),
            actions: Vec::new(),
            hints: Default::default(),
            expire_timeout: -1,
            time: 0,
        }
    }

    fn receive(history: &NotificationHistory, id: u32) {
        history.apply(&NotificationEvent::Received {
            notification: notification(id),
            replaced: false,
            suppress_popup: true,
        });
    }

    fn expire(history: &NotificationHistory, id: u32) {
        history.apply(&NotificationEvent::Archived(notification(id)));
        history.apply(&NotificationEvent::Closed {
            id,
            reason: ClosedReason::Expired,
        });
    }

    fn ids(history: &NotificationHistory) -> Vec<u32> {
        history.entries().iter().map(|entry| entry.id).collect()
    }

    #[test]
    fn open_notifications_come_before_expired_ones() {
        let history = NotificationHistory::new();
        for id in [1, 2, 3, 4] {
            receive(&history, id);
        }
        expire(&history, 4);
        expire(&history, 2);

        assert_eq!(ids(&history), [3, 1, 2, 4]);
        assert!(history.is_open(3));
        assert!(!history.is_open(4));
    }

    #[test]
    fn a_closed_notification_is_dropped() {
        let history = NotificationHistory::new();
        receive(&history, 1);
        let closed = NotificationEvent::Closed {
            id: 1,
            reason: ClosedReason::DismissedByUser,
        };
        assert!(history.apply(&closed));
        assert!(!history.apply(&closed));
        assert!(ids(&history).is_empty());
    }

    #[test]
    fn forgetting_and_clearing_leave_the_open_ones() {
        let history = NotificationHistory::new();
        for id in [1, 2, 3, 4] {
            receive(&history, id);
        }
        for id in [1, 2, 3] {
            expire(&history, id);
        }
        history.apply(&NotificationEvent::Forgotten(2));
        assert_eq!(ids(&history), [4, 3, 1]);
        history.apply(&NotificationEvent::HistoryCleared);
        assert_eq!(ids(&history), [4]);
    }
}
