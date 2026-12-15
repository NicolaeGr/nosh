//! One notification card.
//!
//! The card shows one notification and plays the exit animation. The core owns
//! the timeout: the card only says when it is on screen and when the pointer
//! is over it.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::time::Duration;

use gtk::glib;
use gtk::prelude::*;
use gtk4 as gtk;
use nosh_core::NotificationCommand;
use nosh_core::{Core, Notification, Urgency};

use super::icon::{notification_icon, themed};
use super::markup::set_body_markup;

const DISMISS: Duration = Duration::from_millis(250);
const ICON_PIXELS: i32 = 24;
const DEFAULT_ACTION: &str = "default";
/// Actions without a button: a click on the card runs the default one, and the
/// close button and the timeout cover the others.
const HIDDEN_ACTIONS: [&str; 3] = [DEFAULT_ACTION, "dismiss", "expire"];

pub struct NotificationCard {
    root: gtk::Box,
    revealer: gtk::Revealer,
    id: u32,
    core: Rc<Core>,
    on_done: Rc<dyn Fn(u32)>,
    dismissal: RefCell<Option<glib::SourceId>>,
    dismissed: Cell<bool>,
    hovered: Cell<bool>,
}

impl NotificationCard {
    /// Builds the card and starts the notification's timeout. Call
    /// [`Self::stop`] when the card is removed early.
    pub fn new(notification: &Notification, core: Rc<Core>, on_done: Rc<dyn Fn(u32)>) -> Rc<Self> {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 4);
        root.add_css_class("NotificationCard");
        for class in ["p-2", "gap-1", "rounded-2xl"] {
            root.add_css_class(class);
        }
        match notification.urgency() {
            Urgency::Critical => root.add_css_class("critical"),
            Urgency::Low => root.add_css_class("low"),
            Urgency::Normal => {}
        }

        let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        header.add_css_class("header");
        header.add_css_class("gap-2");

        let (icon, fallback) = notification_icon(notification, ICON_PIXELS);
        icon.add_css_class("AppIcon");
        if fallback {
            icon.add_css_class("FallbackIcon");
        }
        header.append(&icon);

        let title = gtk::Label::new(Some(&notification.summary));
        title.add_css_class("heading");
        title.add_css_class("Title");
        title.set_xalign(0.0);
        title.set_hexpand(true);
        title.set_single_line_mode(true);
        title.set_max_width_chars(32);
        title.set_ellipsize(gtk::pango::EllipsizeMode::End);
        header.append(&title);

        let time = gtk::Label::new(Some(&format_time(notification.time)));
        time.add_css_class("heading");
        time.add_css_class("Time");
        time.set_xalign(1.0);
        header.append(&time);

        let expand = gtk::Button::new();
        expand.add_css_class("square-icon");
        expand.add_css_class("min-w-0");
        expand.add_css_class("min-h-0");
        expand.add_css_class("ExpandButton");
        expand.set_focus_on_click(false);
        expand.set_child(Some(&gtk::Image::from_icon_name("pan-up-symbolic")));
        expand.set_tooltip_text(Some("Collapse"));
        expand.set_visible(!notification.body.is_empty());
        header.append(&expand);

        let close = gtk::Button::new();
        close.add_css_class("square-icon");
        close.add_css_class("min-w-0");
        close.add_css_class("min-h-0");
        close.add_css_class("CloseButton");
        close.set_focus_on_click(false);
        close.set_child(Some(&gtk::Image::from_icon_name("window-close-symbolic")));
        close.set_tooltip_text(Some("Dismiss"));
        header.append(&close);

        root.append(&header);

        let body = gtk::Label::new(None);
        body.add_css_class("Body");
        body.set_wrap(true);
        body.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        body.set_xalign(0.0);
        body.set_max_width_chars(40);
        body.set_lines(3);
        body.set_ellipsize(gtk::pango::EllipsizeMode::End);
        set_body_markup(&body, &notification.body);

        let revealer = gtk::Revealer::new();
        revealer.set_transition_type(gtk::RevealerTransitionType::SlideDown);
        revealer.set_transition_duration(200);
        revealer.set_child(Some(&body));
        revealer.set_reveal_child(!notification.body.is_empty());
        root.append(&revealer);

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        actions.add_css_class("Actions");
        actions.add_css_class("gap-1");
        actions.add_css_class("mt-2");
        actions.set_homogeneous(true);
        for action in notification
            .actions
            .iter()
            .filter(|action| !HIDDEN_ACTIONS.contains(&action.id.as_str()))
        {
            let button = gtk::Button::new();
            let icon = notification
                .action_icons()
                .then(|| themed(&action.id))
                .flatten();
            match icon {
                Some(icon) => {
                    button.set_icon_name(&icon);
                    button.set_tooltip_text(Some(&action.label));
                }
                None => button.set_label(&action.label),
            }
            button.add_css_class("TextButton");
            button.set_focus_on_click(false);
            let core = Rc::clone(&core);
            let id = notification.id;
            let action_id = action.id.clone();
            button.connect_clicked(move |button| invoke(&core, button, id, &action_id));
            actions.append(&button);
        }
        actions.set_visible(actions.first_child().is_some());
        root.append(&actions);

        if notification.has_default_action() {
            root.set_cursor_from_name(Some("pointer"));
            let click = gtk::GestureClick::new();
            click.set_button(gtk::gdk::BUTTON_PRIMARY);
            let core = Rc::clone(&core);
            let id = notification.id;
            // The buttons and links on the card claim their own clicks.
            click.connect_released(move |click, _, _, _| {
                if let Some(card) = click.widget() {
                    invoke(&core, &card, id, DEFAULT_ACTION);
                }
            });
            root.add_controller(click);
        }

        let card = Rc::new_cyclic(|weak: &Weak<NotificationCard>| {
            let motion = gtk::EventControllerMotion::new();
            {
                let weak = weak.clone();
                motion.connect_enter(move |_, _, _| {
                    if let Some(card) = weak.upgrade() {
                        card.set_hovered(true);
                    }
                });
            }
            {
                let weak = weak.clone();
                motion.connect_leave(move |_| {
                    if let Some(card) = weak.upgrade() {
                        card.set_hovered(false);
                    }
                });
            }
            root.add_controller(motion);

            {
                let weak = weak.clone();
                expand.connect_clicked(move |button| {
                    let Some(card) = weak.upgrade() else {
                        return;
                    };
                    let revealed = !card.revealer.reveals_child();
                    card.revealer.set_reveal_child(revealed);
                    button.set_child(Some(&gtk::Image::from_icon_name(if revealed {
                        "pan-up-symbolic"
                    } else {
                        "pan-down-symbolic"
                    })));
                    button.set_tooltip_text(Some(if revealed { "Collapse" } else { "Expand" }));
                });
            }
            {
                let weak = weak.clone();
                close.connect_clicked(move |_| {
                    if let Some(card) = weak.upgrade() {
                        card.close();
                    }
                });
            }

            Self {
                root,
                revealer,
                id: notification.id,
                core: Rc::clone(&core),
                on_done,
                dismissal: RefCell::new(None),
                dismissed: Cell::new(false),
                hovered: Cell::new(false),
            }
        });

        card.core
            .send(NotificationCommand::StartTimeout(notification.id));
        card
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    /// Sends the dismiss command, then plays the exit animation.
    pub fn close(self: &Rc<Self>) {
        self.core.send(NotificationCommand::Dismiss(self.id));
        self.dismiss();
    }

    /// Starts the timeout again if the pointer held it. A hidden window gets no
    /// leave event, so the session lock calls this.
    pub fn release(&self) {
        self.set_hovered(false);
    }

    /// Plays the exit animation without sending a command. Used when the core
    /// reports that the notification is already gone.
    pub fn dismiss(self: &Rc<Self>) {
        if self.dismissed.replace(true) {
            return;
        }
        self.root.add_css_class("notification-card-dismiss");

        let id = self.id;
        let on_done = Rc::clone(&self.on_done);
        let weak = Rc::downgrade(self);
        let source = glib::timeout_add_local_once(DISMISS, move || {
            // The source is gone once it fires, and `stop` must not remove it.
            if let Some(card) = weak.upgrade() {
                card.dismissal.borrow_mut().take();
            }
            on_done(id);
        });
        *self.dismissal.borrow_mut() = Some(source);
    }

    /// Cancels a pending removal without animating. Called
    /// when the overlay drops the card for another reason.
    pub fn stop(&self) {
        self.dismissed.set(true);
        if let Some(source) = self.dismissal.borrow_mut().take() {
            source.remove();
        }
    }

    fn set_hovered(&self, hovered: bool) {
        if self.hovered.replace(hovered) == hovered || self.dismissed.get() {
            return;
        }
        self.core.send(if hovered {
            NotificationCommand::PauseTimeout(self.id)
        } else {
            NotificationCommand::StartTimeout(self.id)
        });
    }
}

/// Runs an action, with a token that lets the application raise its window.
fn invoke(core: &Core, widget: &impl IsA<gtk::Widget>, id: u32, action: &str) {
    let activation_token = widget
        .display()
        .app_launch_context()
        .startup_notify_id(None::<&gtk::gio::AppInfo>, &[])
        .map(|token| token.to_string());
    core.send(NotificationCommand::Invoke {
        id,
        action: action.to_string(),
        activation_token,
    });
}

pub(crate) fn format_time(unix_seconds: i64) -> String {
    glib::DateTime::from_unix_local(unix_seconds)
        .ok()
        .and_then(|time| time.format("%H:%M").ok())
        .map(|text| text.to_string())
        .unwrap_or_default()
}
