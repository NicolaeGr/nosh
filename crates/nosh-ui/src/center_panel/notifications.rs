//! The notification list of the centre panel.

use std::cell::Cell;
use std::rc::Rc;

use gtk::glib;
use gtk::prelude::*;
use gtk4 as gtk;
use nosh_core::{Core, Notification, NotificationCommand, Urgency};

use super::section_title;
use crate::notifications::{format_time, notification_icon, set_body_markup, NotificationHistory};

const ICON_PIXELS: i32 = 12;

/// The notifications column: a count, a scrolling list grouped by urgency,
/// and a clear-all action.
pub(super) struct NotificationsView {
    root: gtk::Box,
    count: gtk::Label,
    list: gtk::Box,
    clear: gtk::Button,
    core: Rc<Core>,
    history: Rc<NotificationHistory>,
    refresh_queued: Cell<bool>,
}

impl NotificationsView {
    pub(super) fn new(core: Rc<Core>, history: Rc<NotificationHistory>) -> Rc<Self> {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        root.add_css_class("CenterPanelNotifications");
        root.set_hexpand(true);
        root.set_vexpand(true);

        let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let title = section_title("Notifications");
        title.set_hexpand(true);
        let count = gtk::Label::new(Some("0"));
        count.add_css_class("CenterPanelSectionCount");
        count.set_valign(gtk::Align::Center);
        header.append(&title);
        header.append(&count);
        root.append(&header);

        let list = gtk::Box::new(gtk::Orientation::Vertical, 6);
        list.add_css_class("CenterPanelNotificationList");
        list.set_vexpand(true);

        let scroller = gtk::ScrolledWindow::new();
        scroller.add_css_class("CenterPanelNotificationScroll");
        scroller.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        scroller.set_propagate_natural_height(false);
        scroller.set_vexpand(true);
        scroller.set_child(Some(&list));
        root.append(&scroller);

        let clear = gtk::Button::with_label("Clear all");
        clear.add_css_class("CenterPanelClearAll");
        clear.set_focus_on_click(false);
        clear.set_halign(gtk::Align::End);
        root.append(&clear);

        let view = Rc::new(Self {
            root,
            count,
            list,
            clear,
            core,
            history,
            refresh_queued: Cell::new(false),
        });
        let weak = Rc::downgrade(&view);
        view.clear.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.core.send(NotificationCommand::ClearAll);
            }
        });
        view.refresh();
        view
    }

    pub(super) fn widget(&self) -> &gtk::Box {
        &self.root
    }

    /// Refreshes once the pending events are handled, so a burst of them
    /// rebuilds the list once.
    pub(super) fn queue_refresh(self: &Rc<Self>) {
        if self.refresh_queued.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(view) = weak.upgrade() {
                if view.refresh_queued.get() {
                    view.refresh();
                }
            }
        });
    }

    pub(super) fn refresh(self: &Rc<Self>) {
        self.refresh_queued.set(false);
        while let Some(child) = self.list.first_child() {
            self.list.remove(&child);
        }

        let entries = self.history.entries();
        let count = entries.len();
        self.count.set_text(&count.to_string());
        self.clear.set_sensitive(count > 0);

        if entries.is_empty() {
            let empty = gtk::Label::new(Some("No notifications"));
            empty.add_css_class("CenterPanelEmpty");
            empty.set_xalign(0.0);
            self.list.append(&empty);
            return;
        }

        for urgency in [Urgency::Critical, Urgency::Normal, Urgency::Low] {
            let group: Vec<&Notification> = entries
                .iter()
                .filter(|notification| notification.urgency() == urgency)
                .collect();
            if group.is_empty() {
                continue;
            }
            let heading = gtk::Label::new(Some(urgency_title(urgency)));
            heading.add_css_class("CenterPanelGroupTitle");
            heading.set_xalign(0.0);
            self.list.append(&heading);
            for notification in group {
                self.list
                    .append(&notification_row(notification, Rc::downgrade(self)));
            }
        }
    }
}

fn urgency_title(urgency: Urgency) -> &'static str {
    match urgency {
        Urgency::Critical => "Critical",
        Urgency::Normal => "Normal",
        Urgency::Low => "Low",
    }
}

fn notification_row(
    notification: &Notification,
    view: std::rc::Weak<NotificationsView>,
) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Vertical, 3);
    row.add_css_class("CenterPanelNotification");
    match notification.urgency() {
        Urgency::Critical => row.add_css_class("critical"),
        Urgency::Low => row.add_css_class("low"),
        Urgency::Normal => {}
    }

    // The icon shares the first line with the sender, so the title and body
    // keep the full width of the card.
    let header = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let (icon, _) = notification_icon(notification, ICON_PIXELS);
    icon.add_css_class("CenterPanelNotificationIcon");
    icon.set_valign(gtk::Align::Center);

    let app = if notification.app_name.is_empty() {
        "Notification"
    } else {
        notification.app_name.as_str()
    };
    let app_label = gtk::Label::new(Some(app));
    app_label.add_css_class("CenterPanelNotificationApp");
    app_label.set_xalign(0.0);
    app_label.set_hexpand(true);
    app_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    app_label.set_lines(1);

    let time_label = gtk::Label::new(Some(&format_time(notification.time)));
    time_label.add_css_class("CenterPanelNotificationTime");

    let close = gtk::Button::new();
    close.add_css_class("CenterPanelNotificationClose");
    close.set_focus_on_click(false);
    close.set_tooltip_text(Some("Dismiss"));
    close.set_valign(gtk::Align::Center);
    let close_icon = gtk::Image::from_icon_name("window-close-symbolic");
    close.set_child(Some(&close_icon));
    let id = notification.id;
    close.connect_clicked(move |_| {
        if let Some(view) = view.upgrade() {
            view.core.send(if view.history.is_open(id) {
                NotificationCommand::Dismiss(id)
            } else {
                NotificationCommand::Forget(id)
            });
        }
    });

    header.append(&icon);
    header.append(&app_label);
    header.append(&time_label);
    header.append(&close);
    row.append(&header);

    let title_label = gtk::Label::new(Some(&notification.summary));
    title_label.add_css_class("CenterPanelNotificationTitle");
    title_label.set_xalign(0.0);
    title_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    title_label.set_lines(1);
    row.append(&title_label);

    if !notification.body.is_empty() {
        let body_label = gtk::Label::new(None);
        body_label.add_css_class("CenterPanelNotificationBody");
        body_label.set_xalign(0.0);
        body_label.set_wrap(true);
        body_label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        body_label.set_lines(2);
        body_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        set_body_markup(&body_label, &notification.body);
        row.append(&body_label);
    }

    row
}
