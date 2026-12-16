//! The pieces the network, VPN and Bluetooth pages share: a list that keeps its row
//! widgets between updates, and an inline form below a row.

use std::cell::RefCell;

use gtk::prelude::*;
use gtk4 as gtk;

/// One row of a [`RowList`]. The widget outlives updates, so a pointer, the
/// focus and a half-finished click stay where they are.
pub(crate) trait Row {
    type Model;

    fn key(model: &Self::Model) -> &str;
    fn widget(&self) -> gtk::Widget;
    /// Show `model`. Called on every update, also when nothing changed.
    fn update(&self, model: &Self::Model);
}

pub(crate) struct RowList<R> {
    root: gtk::Box,
    rows: RefCell<Vec<(String, R)>>,
    /// A form and the key of the row it belongs to.
    form: RefCell<Option<(String, gtk::Widget)>>,
}

impl<R: Row> RowList<R> {
    pub fn new() -> Self {
        Self {
            root: gtk::Box::new(gtk::Orientation::Vertical, 1),
            rows: RefCell::new(Vec::new()),
            form: RefCell::new(None),
        }
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    /// Match the rows to `models`: update the ones that stay, create the new
    /// ones, drop the rest, and follow the order.
    pub fn update(&self, models: &[R::Model], create: impl Fn() -> R) {
        let mut old = self.rows.take();
        let mut rows = Vec::with_capacity(models.len());
        for model in models {
            let key = R::key(model);
            let entry = match old.iter().position(|(old, _)| old == key) {
                Some(index) => old.remove(index),
                None => (key.to_string(), create()),
            };
            entry.1.update(model);
            rows.push(entry);
        }
        for (_, row) in old {
            self.root.remove(&row.widget());
        }
        *self.rows.borrow_mut() = rows;
        self.place();
    }

    pub fn for_each(&self, visit: impl Fn(&R)) {
        for (_, row) in self.rows.borrow().iter() {
            visit(row);
        }
    }

    /// Show `form` below the row with this key.
    pub fn show_form(&self, key: &str, form: &gtk::Box) {
        self.hide_form();
        *self.form.borrow_mut() = Some((key.to_string(), form.clone().upcast()));
        self.place();
    }

    pub fn hide_form(&self) {
        let form = self.form.borrow_mut().take();
        if let Some((_, form)) = form {
            self.root.remove(&form);
        }
    }

    /// Put every child in order and leave those already in place alone.
    fn place(&self) {
        let form = self.form.borrow().clone();
        let mut children: Vec<gtk::Widget> = Vec::new();
        let mut placed = false;
        for (key, row) in self.rows.borrow().iter() {
            children.push(row.widget());
            if let Some((target, form)) = &form {
                if target == key {
                    children.push(form.clone());
                    placed = true;
                }
            }
        }
        // The row can drop out of a scan while the user types.
        if let Some((_, form)) = form.filter(|_| !placed) {
            children.push(form);
        }

        let mut previous: Option<gtk::Widget> = None;
        for child in children {
            if child.parent().is_none() {
                self.root.insert_child_after(&child, previous.as_ref());
            } else if child.prev_sibling() != previous {
                self.root.reorder_child_after(&child, previous.as_ref());
            }
            previous = Some(child);
        }
    }
}

/// A question or an input below a row, with a cancel and an accept button.
pub(crate) struct InlineForm {
    root: gtk::Box,
    title: gtk::Label,
    cancel: gtk::Button,
    accept: gtk::Button,
}

impl InlineForm {
    pub fn new(body: &impl IsA<gtk::Widget>, accept: &str, accept_class: &str) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 5);
        root.add_css_class("NetworkPassword");

        let title = gtk::Label::new(None);
        title.add_css_class("NetworkName");
        title.set_xalign(0.0);
        title.set_wrap(true);
        title.set_max_width_chars(34);

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        actions.set_halign(gtk::Align::End);
        let cancel = gtk::Button::with_label("Cancel");
        cancel.add_css_class("NetworkPasswordButton");
        let accept = gtk::Button::with_label(accept);
        accept.add_css_class("NetworkPasswordButton");
        accept.add_css_class(accept_class);
        actions.append(&cancel);
        actions.append(&accept);

        root.append(&title);
        root.append(body);
        root.append(&actions);

        Self {
            root,
            title,
            cancel,
            accept,
        }
    }

    /// A form that asks to confirm, with an explanation.
    pub fn confirm(detail: &str, accept: &str) -> Self {
        let label = gtk::Label::new(Some(detail));
        label.add_css_class("NetworkConfirmDetail");
        label.set_xalign(0.0);
        label.set_wrap(true);
        label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        label.set_max_width_chars(34);
        Self::new(&label, accept, "destructive-action")
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    pub fn set_title(&self, title: &str) {
        self.title.set_text(title);
    }

    pub fn set_accept_visible(&self, visible: bool) {
        self.accept.set_visible(visible);
    }

    pub fn focus_cancel(&self) {
        self.cancel.grab_focus();
    }

    pub fn connect_cancel(&self, callback: impl Fn() + 'static) {
        self.cancel.connect_clicked(move |_| callback());
    }

    pub fn connect_accept(&self, callback: impl Fn() + 'static) {
        self.accept.connect_clicked(move |_| callback());
    }
}

/// A button row with a name on the left and a status on the right.
pub(crate) struct RowButton {
    pub button: gtk::Button,
    pub content: gtk::Box,
    name: gtk::Label,
    status: gtk::Label,
    check: gtk::Image,
}

impl RowButton {
    pub fn new() -> Self {
        let button = gtk::Button::new();
        button.add_css_class("NetworkItem");
        button.set_hexpand(true);

        let content = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let (name, status) = row_labels();
        let check = gtk::Image::from_icon_name("object-select-symbolic");
        check.add_css_class("NetworkCheck");
        content.append(&name);
        content.append(&status);
        content.append(&check);
        button.set_child(Some(&content));

        Self {
            button,
            content,
            name,
            status,
            check,
        }
    }

    pub fn update(&self, name: &str, status: &str, active: bool, connected: bool) {
        self.name.set_text(name);
        self.status.set_text(status);
        set_class(&self.button, "is-active", active);
        set_class(&self.status, "Connected", connected);
        self.check.set_visible(connected);
    }

    pub fn set_failed(&self, failed: bool) {
        set_class(&self.status, "Failed", failed);
    }
}

/// The name and status labels of a row.
pub(crate) fn row_labels() -> (gtk::Label, gtk::Label) {
    let name = gtk::Label::new(None);
    name.add_css_class("NetworkName");
    name.set_xalign(0.0);
    name.set_hexpand(true);
    name.set_ellipsize(gtk::pango::EllipsizeMode::End);

    let status = gtk::Label::new(None);
    status.add_css_class("NetworkStatus");
    status.set_xalign(1.0);
    (name, status)
}

pub(crate) fn set_class(widget: &impl IsA<gtk::Widget>, class: &str, on: bool) {
    if on {
        widget.add_css_class(class);
    } else {
        widget.remove_css_class(class);
    }
}

/// The line that shows an error or a hint. Hidden while empty.
pub(crate) fn message_label() -> gtk::Label {
    let label = gtk::Label::new(None);
    label.add_css_class("NetworkMessage");
    label.set_xalign(0.0);
    label.set_wrap(true);
    label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    label.set_max_width_chars(34);
    label.set_visible(false);
    label
}

pub(crate) fn set_message(label: &gtk::Label, text: &str) {
    label.set_text(text);
    label.set_visible(!text.is_empty());
}

pub(crate) fn section(title: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(title));
    label.add_css_class("NetworkSection");
    label.set_xalign(0.0);
    label
}

pub(crate) fn empty_state(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.add_css_class("NetworkEmpty");
    label.set_xalign(0.0);
    label.set_wrap(true);
    label
}

pub(crate) fn icon_button(icon: &str, tooltip: &str) -> gtk::Button {
    let button = gtk::Button::new();
    button.add_css_class("NetworkIconButton");
    button.set_child(Some(&gtk::Image::from_icon_name(icon)));
    button.set_tooltip_text(Some(tooltip));
    button
}
