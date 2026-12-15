//! The session lock screen.
//!
//! The screen uses the `ext-session-lock-v1` protocol through
//! `gtk4-session-lock`, so the compositor holds every input device and the
//! shell's other windows cannot take focus. One window is assigned to each
//! monitor while the session is locked.
//!
//! The password is checked through `AuthService`. The screen never unlocks on
//! a logind `Unlock` signal alone.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use gtk::gdk;
use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use gtk4 as gtk;
use gtk4_session_lock::Instance;
use nosh_core::{AuthResult, Core, LockMarker, SessionLockCommand};

use crate::auth_request::{next_request_id, secret_from_text};
use nosh_core::AuthCommand;

/// A PAM stack can block on NSS or `pam_faillock`. The screen gives up after
/// this, so the entry does not stay disabled forever.
const UNLOCK_TIMEOUT_SECONDS: u32 = 30;

pub struct LockScreen {
    state: Rc<State>,
}

struct State {
    app: gtk::Application,
    core: Rc<Core>,
    instance: RefCell<Option<Instance>>,
    surfaces: RefCell<Vec<Surface>>,
    locked: Cell<bool>,
    busy: Cell<bool>,
    request: Cell<u64>,
    clock_source: RefCell<Option<glib::SourceId>>,
    /// Prunes the surfaces of unplugged monitors while the lock lasts.
    monitors_watch: RefCell<Option<(gio::ListModel, glib::SignalHandlerId)>>,
    auth_timeout: RefCell<Option<glib::SourceId>>,
    on_unlocked: RefCell<Option<Rc<dyn Fn()>>>,
    marker: Option<LockMarker>,
    /// Set while the lock being requested takes over one a crashed run left.
    recovering: Cell<bool>,
}

/// The widgets of one monitor. The library destroys the window when the lock
/// ends or the monitor disappears.
struct Surface {
    monitor: gdk::Monitor,
    window: gtk::ApplicationWindow,
    entry: gtk::PasswordEntry,
    error: gtk::Label,
    unlock: gtk::Button,
    clock: gtk::Label,
    date: gtk::Label,
}

impl LockScreen {
    pub fn new(app: &gtk::Application, core: Rc<Core>) -> Self {
        Self {
            state: Rc::new(State {
                app: app.clone(),
                core,
                instance: RefCell::new(None),
                surfaces: RefCell::new(Vec::new()),
                locked: Cell::new(false),
                busy: Cell::new(false),
                request: Cell::new(0),
                clock_source: RefCell::new(None),
                monitors_watch: RefCell::new(None),
                auth_timeout: RefCell::new(None),
                on_unlocked: RefCell::new(None),
                marker: LockMarker::from_env(),
                recovering: Cell::new(false),
            }),
        }
    }

    pub fn lock(&self) {
        self.state.start();
    }

    /// Locks when the previous run left a marker behind.
    ///
    /// A crash while locked leaves the compositor holding the session, so the
    /// restarted shell has to ask for the lock again. `misc:allow_session_lock_restore`
    /// in Hyprland lets the new client take the existing lock over.
    pub fn lock_if_pending(&self) -> bool {
        let pending = self
            .state
            .marker
            .as_ref()
            .is_some_and(|marker| marker.exists());
        if pending && self.state.instance.borrow().is_none() {
            self.state.recovering.set(true);
            self.state.start();
        }
        pending
    }

    /// True from the moment a lock is requested until the session unlocks.
    pub fn is_locked(&self) -> bool {
        self.state.instance.borrow().is_some()
    }

    /// True once the compositor has confirmed the lock.
    pub fn is_confirmed(&self) -> bool {
        self.state.locked.get()
    }

    /// Sets what runs once the lock is gone: after an unlock, and after the
    /// compositor refused the lock.
    pub fn set_unlocked_handler(&self, handler: Rc<dyn Fn()>) {
        *self.state.on_unlocked.borrow_mut() = Some(handler);
    }

    pub fn handle_auth(&self, result: &AuthResult) {
        let state = &self.state;
        if !state.busy.get() || state.request.get() != result.request_id {
            return;
        }
        state.stop_auth_timeout();

        match &result.error {
            Some(message) => state.show_failure(message),
            None => {
                state.set_error("");
                for surface in state.surfaces.borrow().iter() {
                    surface.unlock.set_label("Unlocking…");
                }
                state.unlock();
            }
        }
    }
}

impl State {
    fn start(self: &Rc<Self>) {
        if self.instance.borrow().is_some() {
            return;
        }
        if !gtk4_session_lock::is_supported() {
            tracing::error!(
                "the compositor does not support ext-session-lock, the session cannot be locked"
            );
            self.recovering.set(false);
            self.clear_marker();
            return;
        }

        let instance = Instance::new();

        {
            let weak = Rc::downgrade(self);
            instance.connect_locked(move |_| {
                let Some(state) = weak.upgrade() else {
                    return;
                };
                state.locked.set(true);
                state.recovering.set(false);
                // Lets a pending suspend continue and sets logind's LockedHint.
                state.core.send(SessionLockCommand::Locked);
                state.set_error("");
                state.start_clock();
                for surface in state.surfaces.borrow().iter() {
                    surface.entry.grab_focus();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            instance.connect_monitor(move |instance, monitor| {
                let Some(state) = weak.upgrade() else {
                    return;
                };
                state.add_surface(instance, monitor);
            });
        }
        {
            let weak = Rc::downgrade(self);
            instance.connect_unlocked(move |_| {
                let Some(state) = weak.upgrade() else {
                    return;
                };
                state.teardown();
                // The lock is no longer held, so a restart must not reclaim it.
                state.clear_marker();
                state.core.send(SessionLockCommand::Unlocked);
                let handler = state.on_unlocked.borrow().clone();
                if let Some(handler) = handler {
                    handler();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            instance.connect_failed(move |_| {
                if let Some(state) = weak.upgrade() {
                    state.fail();
                }
            });
        }

        *self.instance.borrow_mut() = Some(instance.clone());
        self.watch_monitors();
        // Write the marker before the request, so a crash between the two
        // still re-locks on the next start. A panic after `locked` keeps it.
        self.write_marker();
        if !instance.lock() {
            // `failed` may already have run before `lock` returned.
            self.fail();
        }
    }

    /// Handles a lock the compositor refused, at once or later. Runs once per
    /// request, and restores the shell through the unlocked handler.
    fn fail(&self) {
        if self.instance.borrow().is_none() {
            return;
        }
        if self.recovering.get() {
            // The marker stays, so the next start tries the takeover again.
            tracing::error!(
                "the compositor refused to hand over the lock the previous run held; \
                 the session stays locked by the crashed shell. Set \
                 misc:allow_session_lock_restore = true in Hyprland so a restarted \
                 shell can take the lock over"
            );
        } else {
            tracing::error!("the compositor refused the session lock, the session is not locked");
        }
        let keep_marker = self.recovering.get();
        self.teardown();
        if !keep_marker {
            self.clear_marker();
        }
        self.core.send(SessionLockCommand::Unlocked);

        // `failed` can fire inside `lock`, while the caller is still running.
        // The handler restores the overlays and bars from the main loop.
        let handler = self.on_unlocked.borrow().clone();
        if let Some(handler) = handler {
            glib::idle_add_local_once(move || handler());
        }
    }

    fn unlock(&self) {
        let instance = self.instance.borrow().clone();
        if let Some(instance) = instance {
            instance.unlock();
        }
    }

    /// Clears all state after a failed lock or a successful unlock. The caller
    /// decides whether the marker goes.
    fn teardown(&self) {
        self.locked.set(false);
        self.busy.set(false);
        self.request.set(0);
        if let Some(source) = self.clock_source.borrow_mut().take() {
            source.remove();
        }
        self.stop_auth_timeout();
        if let Some((monitors, handler)) = self.monitors_watch.borrow_mut().take() {
            monitors.disconnect(handler);
        }
        self.surfaces.borrow_mut().clear();
        *self.instance.borrow_mut() = None;
        self.recovering.set(false);
    }

    fn write_marker(&self) {
        let Some(marker) = &self.marker else {
            tracing::warn!(
                "XDG_RUNTIME_DIR is not set, so a lock cannot be recovered after a crash"
            );
            return;
        };
        if let Err(error) = marker.set() {
            tracing::warn!(
                %error,
                path = %marker.path().display(),
                "the lock marker could not be written"
            );
        }
    }

    fn clear_marker(&self) {
        if let Some(marker) = &self.marker {
            marker.clear();
        }
    }

    fn add_surface(self: &Rc<Self>, instance: &Instance, monitor: &gdk::Monitor) {
        let surface = build_surface(&self.app, monitor);

        {
            let state = Rc::clone(self);
            surface
                .entry
                .connect_activate(move |entry| state.submit(entry));
        }
        {
            let state = Rc::clone(self);
            let entry = surface.entry.clone();
            surface
                .unlock
                .connect_clicked(move |_| state.submit(&entry));
        }

        // A monitor plugged in mid-lock joins the others as they are: the
        // message they show, and locked controls while a check runs.
        let message = self
            .surfaces
            .borrow()
            .first()
            .map(|other| other.error.text());
        if let Some(message) = message {
            surface.error.set_text(&message);
        }
        if self.busy.get() {
            surface.entry.set_sensitive(false);
            surface.unlock.set_sensitive(false);
            surface.unlock.set_label("Unlocking…");
        }

        instance.assign_window_to_monitor(&surface.window, monitor);
        surface.entry.grab_focus();
        self.surfaces.borrow_mut().push(surface);
        self.update_clock();
    }

    fn submit(self: &Rc<Self>, entry: &gtk::PasswordEntry) {
        if self.busy.get() {
            return;
        }

        let password = entry.text();
        if password.is_empty() {
            self.set_error("Enter your password");
            entry.grab_focus();
            return;
        }

        let request_id = next_request_id();
        self.request.set(request_id);
        self.busy.set(true);
        self.set_error("");
        for surface in self.surfaces.borrow().iter() {
            surface.entry.set_text("");
            surface.entry.set_sensitive(false);
            surface.unlock.set_sensitive(false);
            surface.unlock.set_label("Unlocking…");
        }

        self.core.send(AuthCommand::Authenticate {
            request_id,
            username: glib::user_name().to_string_lossy().into_owned(),
            password: secret_from_text(&password),
        });
        self.start_auth_timeout();
    }

    fn start_auth_timeout(self: &Rc<Self>) {
        self.stop_auth_timeout();
        let weak = Rc::downgrade(self);
        let source = glib::timeout_add_seconds_local_once(UNLOCK_TIMEOUT_SECONDS, move || {
            let Some(state) = weak.upgrade() else {
                return;
            };
            // The source is finished once this runs. Removing it again would
            // make GLib abort the shell while the session stays locked.
            state.auth_timeout.borrow_mut().take();
            if !state.busy.get() {
                return;
            }
            // The late result no longer matches, so it is ignored.
            state.request.set(0);
            state.show_failure("Authentication timed out. Try again.");
        });
        *self.auth_timeout.borrow_mut() = Some(source);
    }

    fn stop_auth_timeout(&self) {
        if let Some(source) = self.auth_timeout.borrow_mut().take() {
            source.remove();
        }
    }

    fn show_failure(&self, message: &str) {
        self.busy.set(false);
        self.set_error(message);
        for surface in self.surfaces.borrow().iter() {
            surface.entry.set_sensitive(true);
            surface.entry.grab_focus();
            surface.unlock.set_sensitive(true);
            surface.unlock.set_label("Unlock");
        }
    }

    fn set_error(&self, message: &str) {
        for surface in self.surfaces.borrow().iter() {
            surface.error.set_text(message);
        }
    }

    fn start_clock(self: &Rc<Self>) {
        self.update_clock();
        if self.clock_source.borrow().is_some() {
            return;
        }
        self.arm_clock();
    }

    /// Wakes once at the next minute boundary, which is all the clock shows.
    fn arm_clock(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        let source = glib::timeout_add_local_once(until_next_minute(), move || {
            let Some(state) = weak.upgrade() else {
                return;
            };
            // The source is finished; removing it again would abort.
            state.clock_source.borrow_mut().take();
            if !state.locked.get() {
                return;
            }
            state.update_clock();
            state.arm_clock();
        });
        *self.clock_source.borrow_mut() = Some(source);
    }

    fn update_clock(&self) {
        let now = glib::DateTime::now_local().ok();
        let time = now
            .as_ref()
            .and_then(|date| date.format("%H:%M").ok())
            .map(|value| value.to_string())
            .unwrap_or_default();
        let day = now
            .as_ref()
            .and_then(|date| date.format("%A, %-d %B").ok())
            .map(|value| value.to_string())
            .unwrap_or_default();

        for surface in self.surfaces.borrow().iter() {
            surface.clock.set_text(&time);
            surface.date.set_text(&day);
        }
    }

    fn watch_monitors(self: &Rc<Self>) {
        let Some(display) = gdk::Display::default() else {
            return;
        };
        let monitors = display.monitors();
        let weak = Rc::downgrade(self);
        let handler = monitors.connect_items_changed(move |_, _, _, _| {
            if let Some(state) = weak.upgrade() {
                state.prune_surfaces();
            }
        });
        *self.monitors_watch.borrow_mut() = Some((monitors, handler));
    }

    /// Drops surfaces whose monitor is gone. The library destroys the window
    /// on its own, so the stale entry would only keep the widgets alive.
    fn prune_surfaces(&self) {
        let Some(display) = gdk::Display::default() else {
            return;
        };
        let monitors = display.monitors();
        self.surfaces.borrow_mut().retain(|surface| {
            (0..monitors.n_items()).any(|index| {
                monitors
                    .item(index)
                    .and_then(|object| object.downcast::<gdk::Monitor>().ok())
                    .is_some_and(|monitor| monitor == surface.monitor)
            })
        });
    }
}

fn build_surface(app: &gtk::Application, monitor: &gdk::Monitor) -> Surface {
    let window = gtk::ApplicationWindow::new(app);
    window.set_decorated(false);
    window.add_css_class("LockScreen");

    let background = gtk::Box::new(gtk::Orientation::Vertical, 0);
    background.add_css_class("LockBackground");
    background.set_hexpand(true);
    background.set_vexpand(true);

    let clock = gtk::Label::new(None);
    clock.add_css_class("LockClock");
    clock.set_xalign(0.5);

    let date = gtk::Label::new(None);
    date.add_css_class("LockDate");
    date.set_xalign(0.5);

    let card = gtk::Box::new(gtk::Orientation::Vertical, 0);
    card.add_css_class("LockCard");
    card.set_halign(gtk::Align::Center);
    card.set_valign(gtk::Align::Center);

    let identity = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    identity.add_css_class("LockIdentity");
    identity.set_halign(gtk::Align::Center);

    let avatar_frame = gtk::Box::new(gtk::Orientation::Vertical, 0);
    avatar_frame.add_css_class("LockAvatarFrame");
    let avatar = gtk::Image::from_icon_name("avatar-default-symbolic");
    avatar.add_css_class("LockAvatar");
    avatar.set_pixel_size(26);
    avatar_frame.append(&avatar);
    identity.append(&avatar_frame);

    let names = gtk::Box::new(gtk::Orientation::Vertical, 1);
    let name = gtk::Label::new(Some(&user_name()));
    name.add_css_class("LockName");
    name.set_xalign(0.0);
    names.append(&name);
    let host = gtk::Label::new(Some(&format!("on {}", host_name())));
    host.add_css_class("LockHost");
    host.set_xalign(0.0);
    names.append(&host);
    identity.append(&names);

    card.append(&identity);

    let entry = gtk::PasswordEntry::new();
    entry.add_css_class("LockPassword");
    entry.set_show_peek_icon(true);
    entry.set_placeholder_text(Some("Password"));
    entry.set_width_chars(20);
    card.append(&entry);

    let error = gtk::Label::new(None);
    error.add_css_class("LockError");
    error.set_xalign(0.5);
    error.set_wrap(true);
    card.append(&error);

    let unlock = gtk::Button::with_label("Unlock");
    unlock.add_css_class("LockPrimary");
    card.append(&unlock);

    let top = gtk::Box::new(gtk::Orientation::Vertical, 0);
    top.set_vexpand(true);
    let bottom = gtk::Box::new(gtk::Orientation::Vertical, 0);
    bottom.set_vexpand(true);

    background.append(&top);
    background.append(&clock);
    background.append(&date);
    background.append(&card);
    background.append(&bottom);

    // Clicking empty space puts the caret back in the password field. Clicking
    // the button still runs its own handler.
    {
        let entry = entry.clone();
        let click = gtk::GestureClick::new();
        click.connect_pressed(move |_, _, _, _| {
            entry.grab_focus();
        });
        background.add_controller(click);
    }

    window.set_child(Some(&background));

    Surface {
        monitor: monitor.clone(),
        window,
        entry,
        error,
        unlock,
        clock,
        date,
    }
}

fn user_name() -> String {
    let name = glib::user_name().to_string_lossy().into_owned();
    if name.is_empty() {
        "Session".to_string()
    } else {
        name
    }
}

fn host_name() -> String {
    let host = glib::host_name().to_string();
    if host.is_empty() {
        "this computer".to_string()
    } else {
        host
    }
}

/// The time until the next minute starts, with a little slack so the clock
/// reads the new minute when it wakes.
fn until_next_minute() -> Duration {
    let seconds = glib::DateTime::now_local()
        .map(|now| now.seconds().clamp(0.0, 60.0))
        .unwrap_or(0.0);
    millis_until_next_minute(seconds)
}

fn millis_until_next_minute(seconds: f64) -> Duration {
    let left = ((60.0 - seconds) * 1000.0).ceil().max(0.0) as u64;
    Duration::from_millis(left.max(1) + 20)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wakes_just_after_the_next_minute() {
        assert_eq!(millis_until_next_minute(0.0), Duration::from_millis(60_020));
        assert_eq!(millis_until_next_minute(59.5), Duration::from_millis(520));
        assert_eq!(
            millis_until_next_minute(12.345_678),
            Duration::from_millis(47_675)
        );
    }

    #[test]
    fn never_wakes_at_once() {
        assert_eq!(millis_until_next_minute(60.0), Duration::from_millis(21));
    }
}
