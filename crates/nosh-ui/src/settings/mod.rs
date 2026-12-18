//! The settings window: a small, ordinary toplevel for the shell's settings.
//!
//! It is not a layer surface. It has a fixed size, so tiling compositors such
//! as Hyprland and sway float it. A change shows at once as a preview. Save
//! keeps it and closes the window; Cancel, Escape, or closing the window
//! brings back what was saved.
//!
//! `config.toml` holds the defaults and is never written. Save stores what
//! differs from it in `$XDG_STATE_HOME/nosh/settings.toml`.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

use gtk::gdk;
use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use gtk4 as gtk;
use nosh_core::{Corner, QuickToggle, ShellSettings};

const WIDTH: i32 = 380;
const CORNER_LABELS: [&str; 4] = ["Top left", "Top right", "Bottom left", "Bottom right"];

type ChangeHandler = Rc<dyn Fn(&ShellSettings)>;

pub struct SettingsWindow {
    inner: Rc<Inner>,
}

struct Inner {
    window: gtk::ApplicationWindow,
    notifications: gtk::DropDown,
    toggles: Vec<(QuickToggle, gtk::CheckButton)>,
    status: gtk::Label,
    save: gtk::Button,
    /// From `config.toml`. Save stores only what differs from these.
    defaults: ShellSettings,
    /// What the last save kept, and what Cancel goes back to.
    saved: RefCell<ShellSettings>,
    /// What the window shows, saved or not.
    shown: RefCell<ShellSettings>,
    /// The overrides file, when the state directory is known.
    overrides: Option<PathBuf>,
    saving: Cell<bool>,
    change_handler: RefCell<Option<ChangeHandler>>,
    reload_handler: RefCell<Option<Rc<dyn Fn()>>>,
}

impl SettingsWindow {
    pub fn new(
        app: &gtk::Application,
        defaults: ShellSettings,
        current: ShellSettings,
        overrides: Option<PathBuf>,
    ) -> Self {
        let window = gtk::ApplicationWindow::new(app);
        window.set_title(Some("nosh settings"));
        window.add_css_class("Settings");
        window.set_default_size(WIDTH, -1);
        // A fixed size makes tiling compositors float the window.
        window.set_resizable(false);
        window.set_hide_on_close(true);

        let root = gtk::Box::new(gtk::Orientation::Vertical, 14);
        root.add_css_class("SettingsContent");

        let position = gtk::Box::new(gtk::Orientation::Horizontal, 16);
        let position_label = gtk::Label::new(Some("Notifications"));
        position_label.set_xalign(0.0);
        position_label.set_hexpand(true);
        let notifications = gtk::DropDown::from_strings(&CORNER_LABELS);
        notifications.set_tooltip_text(Some("The corner notification cards stack in"));
        position_label.set_mnemonic_widget(Some(&notifications));
        position.append(&position_label);
        position.append(&notifications);

        let toggles_title = gtk::Label::new(Some("Quick settings toggles"));
        toggles_title.add_css_class("SettingsHeading");
        toggles_title.set_xalign(0.0);
        let grid = gtk::Grid::new();
        grid.set_row_spacing(4);
        grid.set_column_spacing(16);
        grid.set_column_homogeneous(true);
        let toggles: Vec<(QuickToggle, gtk::CheckButton)> = QuickToggle::ALL
            .into_iter()
            .enumerate()
            .map(|(index, toggle)| {
                let check = gtk::CheckButton::with_label(toggle_label(toggle));
                grid.attach(&check, (index % 2) as i32, (index / 2) as i32, 1, 1);
                (toggle, check)
            })
            .collect();
        let toggles_box = gtk::Box::new(gtk::Orientation::Vertical, 6);
        toggles_box.append(&toggles_title);
        toggles_box.append(&grid);

        let status = gtk::Label::new(None);
        status.add_css_class("SettingsStatus");
        status.set_xalign(0.0);
        status.set_wrap(true);
        status.set_visible(false);

        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let reload = gtk::Button::with_label("Reload shell");
        reload.add_css_class("SettingsReload");
        reload.set_tooltip_text(Some("Restart nosh and read its config again"));
        let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        let cancel = gtk::Button::with_label("Cancel");
        cancel.add_css_class("SettingsCancel");
        let save = gtk::Button::with_label("Save");
        save.add_css_class("SettingsSave");
        save.add_css_class("suggested-action");
        buttons.append(&reload);
        buttons.append(&spacer);
        buttons.append(&cancel);
        buttons.append(&save);

        root.append(&position);
        root.append(&toggles_box);
        root.append(&status);
        root.append(&buttons);
        window.set_child(Some(&root));
        window.set_default_widget(Some(&save));

        let inner = Rc::new(Inner {
            window,
            notifications,
            toggles,
            status,
            save,
            defaults,
            saved: RefCell::new(current.clone()),
            shown: RefCell::new(current.clone()),
            overrides,
            saving: Cell::new(false),
            change_handler: RefCell::new(None),
            reload_handler: RefCell::new(None),
        });
        inner.show(&current);

        {
            let weak = Rc::downgrade(&inner);
            inner.notifications.connect_selected_notify(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.preview();
                }
            });
        }
        for (_, check) in &inner.toggles {
            let weak = Rc::downgrade(&inner);
            check.connect_toggled(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.preview();
                }
            });
        }
        {
            let weak = Rc::downgrade(&inner);
            inner.save.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.save();
                }
            });
        }
        {
            let window = inner.window.clone();
            cancel.connect_clicked(move |_| window.close());
        }
        {
            let weak = Rc::downgrade(&inner);
            reload.connect_clicked(move |_| {
                let handler = weak
                    .upgrade()
                    .and_then(|inner| inner.reload_handler.borrow().clone());
                if let Some(handler) = handler {
                    handler();
                }
            });
        }
        {
            // Every way of closing without Save drops the preview.
            let weak = Rc::downgrade(&inner);
            inner.window.connect_close_request(move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.revert();
                }
                glib::Propagation::Proceed
            });
        }
        let keys = gtk::EventControllerKey::new();
        {
            let window = inner.window.clone();
            keys.connect_key_pressed(move |_, key, _, _| {
                if key == gdk::Key::Escape {
                    window.close();
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            });
        }
        inner.window.add_controller(keys);

        Self { inner }
    }

    /// Runs with the settings to show after every change in the window,
    /// saved or not, and again with the saved ones on Cancel.
    pub fn set_change_handler(&self, handler: ChangeHandler) {
        *self.inner.change_handler.borrow_mut() = Some(handler);
    }

    /// Runs when the reload button is pressed.
    pub fn set_reload_handler(&self, handler: Rc<dyn Fn()>) {
        *self.inner.reload_handler.borrow_mut() = Some(handler);
    }

    pub fn present(&self) {
        self.inner.status.set_visible(false);
        self.inner.window.present();
    }

    /// Closes without saving.
    pub fn close(&self) {
        if self.inner.window.is_visible() {
            self.inner.window.close();
        }
    }
}

impl Inner {
    /// Sets the controls to `settings`.
    fn show(&self, settings: &ShellSettings) {
        self.notifications
            .set_selected(corner_index(settings.notifications));
        for (toggle, check) in &self.toggles {
            check.set_active(!settings.hidden_toggles.contains(toggle));
        }
    }

    /// The settings the controls show.
    fn read(&self) -> ShellSettings {
        ShellSettings {
            notifications: Corner::ALL
                .get(self.notifications.selected() as usize)
                .copied()
                .unwrap_or(Corner::TopRight),
            hidden_toggles: self
                .toggles
                .iter()
                .filter(|(_, check)| !check.is_active())
                .map(|(toggle, _)| *toggle)
                .collect(),
        }
    }

    fn preview(&self) {
        let settings = self.read();
        if *self.shown.borrow() == settings {
            return;
        }
        *self.shown.borrow_mut() = settings.clone();
        let handler = self.change_handler.borrow().clone();
        if let Some(handler) = handler {
            handler(&settings);
        }
    }

    fn revert(&self) {
        let saved = self.saved.borrow().clone();
        self.show(&saved);
        self.preview();
    }

    /// Writes the overrides on a worker thread, then closes the window. A
    /// failure keeps the window open and says why.
    fn save(self: &Rc<Self>) {
        if self.saving.get() {
            return;
        }
        let chosen = self.shown.borrow().clone();
        let Some(path) = self.overrides.clone() else {
            self.show_status("The state directory is unknown, so nothing can be saved");
            return;
        };
        self.saving.set(true);
        self.save.set_sensitive(false);
        let defaults = self.defaults.clone();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let to_save = chosen.clone();
            let result = gio::spawn_blocking(move || {
                nosh_core::save_settings_overrides(&path, &defaults, &to_save)
            })
            .await
            .unwrap_or_else(|_| Err("the save thread panicked".to_string()));
            let Some(inner) = weak.upgrade() else {
                return;
            };
            inner.saving.set(false);
            inner.save.set_sensitive(true);
            match result {
                Ok(()) => {
                    *inner.saved.borrow_mut() = chosen;
                    inner.status.set_visible(false);
                    // Closing now reverts to what was just saved, which is
                    // what the window shows unless it changed meanwhile.
                    inner.window.close();
                }
                Err(error) => {
                    tracing::warn!(%error, "the shell settings could not be saved");
                    inner.show_status(&format!("Not saved: {error}"));
                }
            }
        });
    }

    fn show_status(&self, message: &str) {
        self.status.set_text(message);
        self.status.set_visible(true);
    }
}

fn toggle_label(toggle: QuickToggle) -> &'static str {
    match toggle {
        QuickToggle::Network => "Network",
        QuickToggle::Bluetooth => "Bluetooth",
        QuickToggle::Vpn => "VPN",
        QuickToggle::KdeConnect => "KDE Connect",
        QuickToggle::PowerProfile => "Power profile",
        QuickToggle::Airplane => "Airplane",
        QuickToggle::DoNotDisturb => "Do Not Disturb",
        QuickToggle::Caffeine => "Caffeine",
    }
}

fn corner_index(corner: Corner) -> u32 {
    Corner::ALL
        .iter()
        .position(|item| *item == corner)
        .unwrap_or_default() as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_corner_has_a_label() {
        assert_eq!(CORNER_LABELS.len(), Corner::ALL.len());
    }

    #[test]
    fn corner_indices_follow_the_order_of_all() {
        for (index, corner) in Corner::ALL.iter().enumerate() {
            assert_eq!(corner_index(*corner), index as u32);
        }
    }
}
