//! The power menu overlay.
//!
//! The flow is one action, one confirmation, then the logind command. The
//! menu hides as soon as the command is sent. When logind answers `challenge`
//! for the action, polkit asks for the password through the shell's polkit
//! prompt, which needs the keyboard the menu would otherwise hold. A failure
//! of the action the menu sent brings the menu back with the message.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk::gdk;
use gtk::glib;
use gtk::prelude::*;
use gtk4 as gtk;
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use nosh_core::{Command, Core, PowerAction, PowerModel};

const ACTIONS_PAGE: &str = "actions";
const CONFIRM_PAGE: &str = "confirm";

/// What the menu knows about the logind actions.
enum Availability {
    /// logind has not answered yet. Every action stays clickable and logind
    /// decides when it is sent.
    Unknown,
    Known(PowerModel),
    /// logind or the system bus is missing. Only Log out is still tried.
    Unavailable,
}

impl Availability {
    fn allows(&self, action: PowerAction) -> bool {
        match self {
            Self::Unknown => true,
            Self::Known(model) => model.supports(action),
            Self::Unavailable => action == PowerAction::Logout,
        }
    }

    fn requires_auth(&self, action: PowerAction) -> bool {
        matches!(self, Self::Known(model) if model.requires_auth(action))
    }
}

pub struct PowerMenuWindow {
    window: gtk::ApplicationWindow,
    inner: Rc<Inner>,
}

struct Inner {
    core: Rc<Core>,
    window: gtk::ApplicationWindow,
    background: gtk::Box,
    stack: gtk::Stack,
    lock: gtk::Button,
    actions: Vec<(PowerAction, gtk::Button)>,
    status: gtk::Label,
    action_label: gtk::Label,
    hint: gtk::Label,
    error: gtk::Label,
    confirm: gtk::Button,
    cancel: gtk::Button,
    /// The action on the confirmation page.
    pending: Cell<Option<PowerAction>>,
    /// The action sent to logind while the menu is hidden. Only its failure
    /// brings the menu back; opening or closing the menu forgets it.
    sent: Cell<Option<PowerAction>>,
    availability: RefCell<Availability>,
    lock_handler: RefCell<Option<Rc<dyn Fn()>>>,
}

impl PowerMenuWindow {
    pub fn new(app: &gtk::Application, core: Rc<Core>) -> Self {
        let window = gtk::ApplicationWindow::new(app);
        window.set_decorated(false);
        window.init_layer_shell();
        window.set_namespace(Some("nosh-power-menu"));
        window.set_layer(Layer::Overlay);
        window.set_exclusive_zone(-1);
        window.set_keyboard_mode(KeyboardMode::Exclusive);
        for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
            window.set_anchor(edge, true);
        }
        window.add_css_class("PowerMenu");
        window.set_visible(false);

        let background = gtk::Box::new(gtk::Orientation::Vertical, 0);
        background.add_css_class("PowerMenuBackground");
        background.set_hexpand(true);
        background.set_vexpand(true);

        let card = gtk::Box::new(gtk::Orientation::Vertical, 0);
        card.add_css_class("PowerCard");
        card.set_halign(gtk::Align::Center);
        card.set_valign(gtk::Align::Center);
        card.set_can_focus(true);

        let title = gtk::Label::new(Some("Session"));
        title.add_css_class("PowerTitle");
        title.set_xalign(0.0);
        card.append(&title);

        let subtitle = gtk::Label::new(Some(&session_line()));
        subtitle.add_css_class("PowerSubtitle");
        subtitle.set_xalign(0.0);
        card.append(&subtitle);

        let (actions_page, actions, lock_button) = build_actions();
        let status = gtk::Label::new(Some("Session actions are unavailable"));
        status.add_css_class("PowerStatus");
        status.set_xalign(0.0);
        status.set_wrap(true);
        status.set_visible(false);
        actions_page.append(&status);
        let confirm = build_confirm();
        let stack = gtk::Stack::new();
        stack.set_transition_type(gtk::StackTransitionType::Crossfade);
        stack.set_transition_duration(180);
        // Each page sets its own height, so the confirmation does not inherit
        // the height of the action list and leave empty space below it.
        stack.set_vhomogeneous(false);
        stack.set_hhomogeneous(false);
        stack.add_named(&actions_page, Some(ACTIONS_PAGE));
        stack.add_named(&confirm.root, Some(CONFIRM_PAGE));
        stack.set_visible_child_name(ACTIONS_PAGE);
        card.append(&stack);

        background.append(&card);

        // A vertical box lays its children out from the top. Two expanding
        // spacers center the card on the output.
        let top = gtk::Box::new(gtk::Orientation::Vertical, 0);
        top.set_vexpand(true);
        let bottom = gtk::Box::new(gtk::Orientation::Vertical, 0);
        bottom.set_vexpand(true);
        background.prepend(&top);
        background.append(&bottom);

        window.set_child(Some(&background));

        let inner = Rc::new(Inner {
            core,
            window: window.clone(),
            background: background.clone(),
            stack,
            lock: lock_button,
            actions,
            status,
            action_label: confirm.action_label,
            hint: confirm.hint,
            error: confirm.error,
            confirm: confirm.confirm,
            cancel: confirm.cancel,
            pending: Cell::new(None),
            sent: Cell::new(None),
            availability: RefCell::new(Availability::Unknown),
            lock_handler: RefCell::new(None),
        });

        {
            let inner = Rc::clone(&inner);
            let lock = inner.lock.clone();
            lock.connect_clicked(move |_| {
                let handler = inner.lock_handler.borrow().clone();
                if let Some(handler) = handler {
                    handler();
                }
            });
        }

        for (action, button) in &inner.actions {
            let action = *action;
            let inner = Rc::clone(&inner);
            button.connect_clicked(move |_| begin_confirm(&inner, action));
        }

        {
            let inner = Rc::clone(&inner);
            let confirm = inner.confirm.clone();
            confirm.connect_clicked(move |_| submit(&inner));
        }
        {
            let inner = Rc::clone(&inner);
            let cancel = inner.cancel.clone();
            cancel.connect_clicked(move |_| show_actions(&inner));
        }

        let click = gtk::GestureClick::new();
        {
            let background = background.clone();
            let inner = Rc::clone(&inner);
            click.connect_pressed(move |_, _, x, y| {
                let target: gtk::Widget = background.clone().upcast();
                if target.pick(x, y, gtk::PickFlags::DEFAULT).as_ref() == Some(&target) {
                    close(&inner);
                }
            });
        }
        background.add_controller(click);

        let keys = gtk::EventControllerKey::new();
        {
            let inner = Rc::clone(&inner);
            keys.connect_key_pressed(move |_, key, _, _| {
                if key != gdk::Key::Escape {
                    return glib::Propagation::Proceed;
                }
                if inner.stack.visible_child_name().as_deref() == Some(CONFIRM_PAGE) {
                    show_actions(&inner);
                } else {
                    close(&inner);
                }
                glib::Propagation::Stop
            });
        }
        window.add_controller(keys);

        let menu = Self { window, inner };
        menu.render_actions();
        menu
    }

    pub fn open(&self, monitor: Option<&gdk::Monitor>) {
        let monitor = monitor
            .cloned()
            .or_else(|| gdk::Display::default()?.monitors().item(0).and_downcast());

        if let Some(monitor) = &monitor {
            let geometry = monitor.geometry();
            // A layer surface with four anchors normally fills the output, but
            // GTK still sizes the child from its own request. The explicit
            // request keeps the dim backdrop and the vertical centering.
            self.inner
                .background
                .set_size_request(geometry.width(), geometry.height());
            self.window.set_monitor(Some(monitor));
        }

        self.inner.sent.set(None);
        show_actions(&self.inner);
        self.window.present();
        focus_first(&self.inner);
    }

    /// Hides the menu and forgets a sent action, so a late failure of it does
    /// not bring the menu back, for example over the lock screen.
    pub fn close(&self) {
        self.inner.sent.set(None);
        close(&self.inner);
    }

    /// Applies the actions that logind accepts on this machine.
    pub fn set_power(&self, model: &PowerModel) {
        *self.inner.availability.borrow_mut() = Availability::Known(model.clone());
        self.render_actions();
    }

    /// Disables the logind actions after logind turned out to be missing.
    pub fn set_unavailable(&self) {
        *self.inner.availability.borrow_mut() = Availability::Unavailable;
        self.render_actions();
    }

    /// Runs when the lock entry is pressed.
    pub fn set_lock_handler(&self, handler: Rc<dyn Fn()>) {
        *self.inner.lock_handler.borrow_mut() = Some(handler);
    }

    /// A logind failure of the action the menu sent reopens the menu on its
    /// confirmation page, so the user can try again. A failure of any other
    /// action is not shown on a page it does not belong to; the caller logs it.
    pub fn show_failure(&self, action: PowerAction, message: &str) {
        let inner = &self.inner;
        if inner.sent.get() != Some(action) {
            tracing::debug!(
                action = action.as_str(),
                "the power menu no longer shows this action, not showing its failure"
            );
            return;
        }
        inner.sent.set(None);
        show_confirm(inner, action);
        inner.error.set_text(message);
        self.window.present();
        inner.cancel.grab_focus();
    }

    fn render_actions(&self) {
        let inner = &self.inner;
        let availability = inner.availability.borrow();

        for (action, button) in &inner.actions {
            let allowed = availability.allows(*action);
            button.set_sensitive(allowed);
            button.set_tooltip_text((!allowed).then_some("Not available on this system"));
        }
        inner
            .status
            .set_visible(matches!(*availability, Availability::Unavailable));
    }
}

fn build_actions() -> (gtk::Box, Vec<(PowerAction, gtk::Button)>, gtk::Button) {
    let root = gtk::Box::new(gtk::Orientation::Vertical, 4);
    root.add_css_class("PowerActions");

    // Locking is a shell action, not a logind session action, so it never
    // depends on the power model.
    let lock = gtk::Button::new();
    lock.add_css_class("PowerAction");
    let lock_row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let lock_icon = gtk::Image::from_icon_name("system-lock-screen-symbolic");
    lock_icon.add_css_class("PowerActionIcon");
    lock_row.append(&lock_icon);
    let lock_label = gtk::Label::new(Some("Lock screen"));
    lock_label.add_css_class("PowerActionLabel");
    lock_label.set_xalign(0.0);
    lock_label.set_hexpand(true);
    lock_row.append(&lock_label);
    let lock_hint = gtk::Label::new(Some("Lock"));
    lock_hint.add_css_class("PowerActionHint");
    lock_hint.set_xalign(1.0);
    lock_row.append(&lock_hint);
    lock.set_child(Some(&lock_row));
    root.append(&lock);

    let mut buttons = Vec::new();
    for action in PowerAction::ALL {
        let button = gtk::Button::new();
        button.add_css_class("PowerAction");
        if action.is_destructive() {
            button.add_css_class("danger");
        }

        let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        let icon = gtk::Image::from_icon_name(action.icon());
        icon.add_css_class("PowerActionIcon");
        row.append(&icon);

        let label = gtk::Label::new(Some(action.label()));
        label.add_css_class("PowerActionLabel");
        label.set_xalign(0.0);
        label.set_hexpand(true);
        row.append(&label);

        let hint = gtk::Label::new(Some(action.hint()));
        hint.add_css_class("PowerActionHint");
        hint.set_xalign(1.0);
        row.append(&hint);

        button.set_child(Some(&row));
        root.append(&button);
        buttons.push((action, button));
    }

    (root, buttons, lock)
}

struct ConfirmWidgets {
    root: gtk::Box,
    action_label: gtk::Label,
    hint: gtk::Label,
    error: gtk::Label,
    confirm: gtk::Button,
    cancel: gtk::Button,
}

fn build_confirm() -> ConfirmWidgets {
    let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
    root.add_css_class("PowerConfirm");

    let action_label = gtk::Label::new(None);
    action_label.add_css_class("PowerConfirmAction");
    action_label.set_xalign(0.0);
    root.append(&action_label);

    let hint = gtk::Label::new(None);
    hint.add_css_class("PowerConfirmHint");
    hint.set_xalign(0.0);
    hint.set_wrap(true);
    root.append(&hint);

    let error = gtk::Label::new(None);
    error.add_css_class("PowerError");
    error.set_xalign(0.0);
    error.set_wrap(true);
    root.append(&error);

    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    buttons.set_halign(gtk::Align::End);
    buttons.add_css_class("PowerConfirmButtons");

    let cancel = gtk::Button::with_label("Cancel");
    cancel.add_css_class("PowerSecondary");
    let confirm = gtk::Button::with_label("Confirm");
    confirm.add_css_class("PowerPrimary");
    buttons.append(&cancel);
    buttons.append(&confirm);
    root.append(&buttons);

    ConfirmWidgets {
        root,
        action_label,
        hint,
        error,
        confirm,
        cancel,
    }
}

fn begin_confirm(inner: &Rc<Inner>, action: PowerAction) {
    if !inner.availability.borrow().allows(action) {
        return;
    }
    show_confirm(inner, action);
    // Cancel takes the focus, so a second Enter never runs the action.
    inner.cancel.grab_focus();
}

/// Fills the confirmation page for the action and shows it.
fn show_confirm(inner: &Rc<Inner>, action: PowerAction) {
    inner.pending.set(Some(action));
    inner.action_label.set_text(action.label());
    let hint = if inner.availability.borrow().requires_auth(action) {
        "The system will ask for your password."
    } else {
        action.hint()
    };
    inner.hint.set_text(hint);
    inner.error.set_text("");
    inner.stack.set_visible_child_name(CONFIRM_PAGE);
}

fn submit(inner: &Rc<Inner>) {
    let Some(action) = inner.pending.get() else {
        return;
    };
    // The menu gets out of the way so a polkit prompt for the action can take
    // the keyboard. A failure brings it back through `show_failure`.
    close(inner);
    inner.sent.set(Some(action));
    inner.core.send(Command::Power(action));
}

fn show_actions(inner: &Rc<Inner>) {
    inner.pending.set(None);
    inner.error.set_text("");
    inner.stack.set_visible_child_name(ACTIONS_PAGE);
    focus_first(inner);
}

/// Focuses Lock, the one entry that loses nothing when Enter is pressed.
fn focus_first(inner: &Rc<Inner>) {
    inner.lock.grab_focus();
}

fn close(inner: &Rc<Inner>) {
    inner.pending.set(None);
    inner.error.set_text("");
    gtk::prelude::GtkWindowExt::set_focus(&inner.window, None::<&gtk::Widget>);
    inner.window.set_visible(false);
}

fn session_line() -> String {
    let user = glib::user_name().to_string_lossy().into_owned();
    match glib::host_name() {
        host if host.is_empty() => user,
        host => format!("{user} · {host}"),
    }
}
