//! The in-memory notification store.
//!
//! Live notifications are the ones their application can still close, replace,
//! or get an action from. A live one that expires moves to the history, which
//! the centre panel lists. Both are capped.
//!
//! IDs start at 1. A replacement reuses the existing ID and keeps its position
//! in the list.

use std::collections::BTreeMap;

use crate::notifications::model::Notification;

/// The most notifications that may be live at once.
pub const MAX_LIVE: usize = 100;
/// The most expired notifications the history keeps.
pub const MAX_HISTORY: usize = 100;

#[derive(Debug, Clone)]
pub struct NotificationStore {
    next_id: u32,
    live: BTreeMap<u32, Notification>,
    /// Newest first.
    history: Vec<Notification>,
}

impl Default for NotificationStore {
    fn default() -> Self {
        Self::new()
    }
}

impl NotificationStore {
    pub fn new() -> Self {
        Self {
            next_id: 1,
            live: BTreeMap::new(),
            history: Vec::new(),
        }
    }

    pub fn next_id(&self) -> u32 {
        self.next_id
    }

    pub fn allocate_id(&mut self) -> u32 {
        let mut id = self.next_id.max(1);
        while self.live.contains_key(&id) || self.in_history(id) {
            id = id.wrapping_add(1).max(1);
        }
        self.next_id = id.wrapping_add(1).max(1);
        id
    }

    pub fn contains(&self, id: u32) -> bool {
        self.live.contains_key(&id)
    }

    pub fn get(&self, id: u32) -> Option<&Notification> {
        self.live.get(&id)
    }

    /// Inserts the notification and returns whether it replaced a live one.
    pub fn insert(&mut self, notification: Notification) -> bool {
        self.live.insert(notification.id, notification).is_some()
    }

    pub fn remove(&mut self, id: u32) -> Option<Notification> {
        self.live.remove(&id)
    }

    /// The oldest live ID, when more than [`MAX_LIVE`] are live.
    pub fn overflow(&self) -> Option<u32> {
        (self.live.len() > MAX_LIVE)
            .then(|| self.live.keys().next().copied())
            .flatten()
    }

    /// The live notifications by ID, which is the arrival order.
    pub fn live(&self) -> impl DoubleEndedIterator<Item = &Notification> {
        self.live.values()
    }

    /// The expired notifications, newest first.
    pub fn history(&self) -> &[Notification] {
        &self.history
    }

    pub fn in_history(&self, id: u32) -> bool {
        self.history.iter().any(|entry| entry.id == id)
    }

    /// Puts an expired notification at the front of the history and drops the
    /// oldest entries above the cap.
    pub fn archive(&mut self, notification: Notification) {
        self.history.retain(|entry| entry.id != notification.id);
        self.history.insert(0, notification);
        self.history.truncate(MAX_HISTORY);
    }

    /// Moves every live notification into the history, except transient ones.
    pub fn archive_live(&mut self) {
        for (_, notification) in std::mem::take(&mut self.live) {
            if !notification.is_transient() {
                self.archive(notification);
            }
        }
    }

    /// Removes one history entry and returns whether it was there.
    pub fn forget(&mut self, id: u32) -> bool {
        let before = self.history.len();
        self.history.retain(|entry| entry.id != id);
        self.history.len() != before
    }

    pub fn clear_history(&mut self) {
        self.history.clear();
    }

    /// Replaces the store with notifications from an earlier run. They all
    /// become history: their popups were already shown, and the applications
    /// behind them hold IDs from a daemon that is gone.
    pub fn restore(&mut self, mut notifications: Vec<Notification>, next_id: u32) {
        let highest = notifications.iter().map(|entry| entry.id).max();
        notifications.sort_by_key(|entry| std::cmp::Reverse((entry.time, entry.id)));
        notifications.truncate(MAX_HISTORY);
        self.live.clear();
        self.history = notifications;
        self.next_id = next_id.max(highest.unwrap_or(0).saturating_add(1)).max(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            time: i64::from(id),
        }
    }

    fn ids<'a>(entries: impl IntoIterator<Item = &'a Notification>) -> Vec<u32> {
        entries.into_iter().map(|entry| entry.id).collect()
    }

    #[test]
    fn ids_are_assigned_in_order() {
        let mut store = NotificationStore::new();
        assert_eq!(store.allocate_id(), 1);
        assert_eq!(store.allocate_id(), 2);
    }

    #[test]
    fn a_replacement_keeps_the_position() {
        let mut store = NotificationStore::new();
        for id in [1, 2, 3] {
            assert!(!store.insert(notification(id)));
        }
        assert!(store.insert(notification(2)));
        assert_eq!(ids(store.live()), [1, 2, 3]);
    }

    #[test]
    fn ids_wrap_past_the_maximum_and_skip_used_ones() {
        let mut store = NotificationStore::new();
        store.next_id = u32::MAX;
        store.insert(notification(1));
        store.archive(notification(2));
        assert_eq!(store.allocate_id(), u32::MAX);
        assert_eq!(store.allocate_id(), 3);
    }

    #[test]
    fn the_history_is_newest_first_and_capped() {
        let mut store = NotificationStore::new();
        let total = MAX_HISTORY as u32 + 5;
        for id in 1..=total {
            store.archive(notification(id));
        }
        assert_eq!(store.history().len(), MAX_HISTORY);
        assert_eq!(store.history()[0].id, total);
        assert!(!store.in_history(5));
        assert!(store.forget(total));
        assert!(!store.forget(total));
    }

    #[test]
    fn too_many_live_notifications_report_the_oldest() {
        let mut store = NotificationStore::new();
        for id in 1..=MAX_LIVE as u32 {
            store.insert(notification(id));
        }
        assert_eq!(store.overflow(), None);
        store.insert(notification(MAX_LIVE as u32 + 1));
        assert_eq!(store.overflow(), Some(1));
    }

    #[test]
    fn restored_notifications_are_history_and_move_the_next_id() {
        let mut store = NotificationStore::new();
        store.restore(vec![notification(3), notification(9)], 4);
        assert_eq!(store.live().count(), 0);
        assert_eq!(ids(store.history()), [9, 3]);
        assert_eq!(store.allocate_id(), 10);
    }
}
