//! The shell's windows and how core events reach them.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;

use gtk::prelude::*;
use gtk::{gdk, glib};
use gtk4 as gtk;
use nosh_core::{
    AuthEvent, BluetoothEvent, Core, Event, KdeConnectEvent, MediaEvent, MenuEvent, MonitorEvent,
    NetworkEvent, NotificationEvent, PanelFeedEvent, PolkitEvent, PowerEvent, SessionLockCommand,
    SessionLockEvent,
};

use super::cli::StartupAction;
use super::state::{Domain, IndicatorChange, ShellState, Update};
use super::style::refresh_user_style;
use crate::bar::BarWindow;
use crate::center_panel::CenterPanelWindow;
use crate::indicator::ChangeIndicator;
use crate::lock_screen::LockScreen;
use crate::menu::MenuManager;
use crate::notifications::{NotificationHistory, NotificationsWindow};
use crate::polkit_prompt::PolkitPromptWindow;
use crate::power_menu::PowerMenuWindow;
use crate::quick_settings::QuickSettingsWindow;
use crate::settings::SettingsWindow;
use nosh_core::{MenuCommand, PolkitCommand};

pub(super) struct Ui {
    app: gtk::Application,
    pub(super) core: Rc<Core>,
    state: RefCell<ShellState>,
    bars: RefCell<BTreeMap<String, BarWindow>>,
    menus: RefCell<MenuManager>,
    quick_settings: Rc<QuickSettingsWindow>,
    power_menu: Rc<PowerMenuWindow>,
    pub(super) lock_screen: Rc<LockScreen>,
    polkit_prompt: Rc<PolkitPromptWindow>,
    center_panel: Rc<CenterPanelWindow>,
    notification_history: Rc<NotificationHistory>,
    notifications: Rc<NotificationsWindow>,
    indicator: Rc<ChangeIndicator>,
    settings: Rc<SettingsWindow>,
    /// Set when the shell should start again once it has quit.
    reload: Rc<Cell<bool>>,
}

/// A session lock forbids mapping a new surface, so the passive overlays stay
/// hidden from the lock request until the compositor reports the unlock.
fn set_passive_overlays_locked(
    notifications: &NotificationsWindow,
    indicator: &ChangeIndicator,
    locked: bool,
) {
    notifications.set_locked(locked);
    indicator.set_locked(locked);
}

impl Ui {
    pub(super) fn new(app: gtk::Application, core: Rc<Core>, reload: Rc<Cell<bool>>) -> Self {
        let indicator = Rc::new(ChangeIndicator::new(&app));
        let lock_screen = Rc::new(LockScreen::new(&app, Rc::clone(&core)));
        let notifications = Rc::new(NotificationsWindow::new(&app, Rc::clone(&core)));
        let power_menu = Rc::new(PowerMenuWindow::new(&app, Rc::clone(&core)));
        let polkit_prompt = Rc::new(PolkitPromptWindow::new(&app, Rc::clone(&core)));
        let quick_settings = Rc::new(QuickSettingsWindow::new(&app, Rc::clone(&core)));
        {
            let weak_settings = Rc::downgrade(&quick_settings);
            let power_menu = Rc::clone(&power_menu);
            quick_settings.set_session_handler(Rc::new(move || {
                let monitor = weak_settings.upgrade().map(|settings| {
                    let monitor = settings.current_monitor();
                    settings.close();
                    monitor
                });
                power_menu.open(monitor.flatten().as_ref());
            }));
        }
        let (defaults, current, overrides) = load_settings();
        quick_settings.set_hidden_toggles(&current.hidden_toggles);
        notifications.set_position(current.notifications);

        let settings = Rc::new(SettingsWindow::new(&app, defaults, current, overrides));
        {
            // Weak: the quick settings handler below holds the settings window.
            let quick_settings = Rc::downgrade(&quick_settings);
            let notifications = Rc::downgrade(&notifications);
            settings.set_change_handler(Rc::new(move |changed| {
                if let Some(quick_settings) = quick_settings.upgrade() {
                    quick_settings.set_hidden_toggles(&changed.hidden_toggles);
                }
                if let Some(notifications) = notifications.upgrade() {
                    notifications.set_position(changed.notifications);
                }
            }));
        }
        {
            let weak_quick_settings = Rc::downgrade(&quick_settings);
            let settings = Rc::clone(&settings);
            quick_settings.set_settings_handler(Rc::new(move || {
                if let Some(quick_settings) = weak_quick_settings.upgrade() {
                    quick_settings.close();
                }
                settings.present();
            }));
        }
        {
            let app = app.downgrade();
            let reload = Rc::clone(&reload);
            settings.set_reload_handler(Rc::new(move || {
                if let Some(app) = app.upgrade() {
                    request_reload(&app, &reload);
                }
            }));
        }

        let notification_history = Rc::new(NotificationHistory::new());
        let center_panel = Rc::new(CenterPanelWindow::new(
            &app,
            Rc::clone(&core),
            Rc::clone(&notification_history),
        ));
        Self {
            app,
            core,
            state: RefCell::new(ShellState::default()),
            bars: RefCell::new(BTreeMap::new()),
            menus: RefCell::new(MenuManager::new()),
            quick_settings,
            power_menu,
            lock_screen,
            polkit_prompt,
            center_panel,
            notification_history,
            notifications,
            indicator,
            settings,
            reload,
        }
    }

    pub(super) fn sync_bars(&self) {
        let Some(display) = gdk::Display::default() else {
            return;
        };

        let monitors = display.monitors();
        let mut live = BTreeMap::new();

        for index in 0..monitors.n_items() {
            let Some(monitor) = monitors.item(index).and_downcast::<gdk::Monitor>() else {
                continue;
            };

            let connector = monitor
                .connector()
                .map(|value| value.to_string())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| format!("monitor-{index}"));
            live.insert(connector, monitor);
        }

        // Drop bars whose output is gone, and bars whose connector came back
        // as a new monitor object (unplugged and replugged, possibly while
        // locked). Destroying a surface is allowed during a session lock, so
        // this runs even while locked and no stale bar survives the unlock.
        self.bars.borrow_mut().retain(|connector, bar| {
            let keep = bar.monitor().is_valid() && live.get(connector) == Some(bar.monitor());
            if !keep {
                bar.destroy();
            }
            keep
        });

        // A session lock does not allow new toplevels. Bars that appear on a
        // monitor plugged in while locked are created after the unlock.
        if self.lock_screen.is_locked() {
            return;
        }

        for (connector, monitor) in live {
            if self.bars.borrow().contains_key(&connector) {
                continue;
            }

            let mut bar = BarWindow::new(
                &self.app,
                &monitor,
                connector.clone(),
                Rc::clone(&self.core),
                Rc::clone(&self.quick_settings),
                Rc::clone(&self.center_panel),
            );
            draw_bar(&mut bar, &self.state.borrow());
            bar.present();
            self.bars.borrow_mut().insert(connector, bar);
        }
    }

    /// Pushes one part of the state to the windows that show it.
    fn render(&self, domain: Domain) {
        let state = self.state.borrow();
        let mut bars = self.bars.borrow_mut();
        let bars = bars.values_mut();
        match domain {
            Domain::Workspaces => bars.for_each(|bar| bar.set_workspaces(&state.workspaces)),
            Domain::Stats => bars.for_each(|bar| bar.set_stats(&state.stats)),
            Domain::Audio => {
                bars.for_each(|bar| bar.set_audio(&state.audio));
                self.quick_settings.set_audio(&state.audio);
            }
            Domain::Battery => {
                bars.for_each(|bar| bar.set_battery(&state.battery));
                self.quick_settings.set_battery(&state.battery);
            }
            Domain::IdleInhibit => {
                bars.for_each(|bar| bar.set_idle_inhibit(&state.idle_inhibit));
                self.quick_settings.set_idle_inhibit(&state.idle_inhibit);
            }
            Domain::PowerProfiles => {
                self.quick_settings
                    .set_power_profiles(state.power_profiles.as_ref());
            }
            Domain::Network => {
                bars.for_each(|bar| bar.set_network(&state.network));
                self.quick_settings.set_network(&state.network);
            }
            Domain::Bluetooth => {
                bars.for_each(|bar| bar.set_bluetooth(&state.bluetooth));
                self.quick_settings.set_bluetooth(&state.bluetooth);
            }
            Domain::KdeConnect => {
                bars.for_each(|bar| bar.set_kdeconnect(&state.kdeconnect));
                self.quick_settings.set_kdeconnect(&state.kdeconnect);
            }
            Domain::Brightness => self.quick_settings.set_brightness(&state.brightness),
            Domain::Tray => bars.for_each(|bar| bar.set_tray(&state.tray, &state.tray_menus)),
            Domain::Media => {
                bars.for_each(|bar| bar.set_media(&state.media));
                self.center_panel.set_media(&state.media);
            }
        }
    }

    fn show_indicator(&self, change: IndicatorChange) {
        // The quick settings panel already shows the value it changed, so the
        // floating indicator would be redundant over the open overlay.
        if self.quick_settings.is_open() {
            return;
        }
        let monitor = self.active_monitor();
        match change {
            IndicatorChange::Audio {
                kind,
                volume,
                muted,
            } => self
                .indicator
                .show_audio(monitor.as_ref(), kind, volume, muted),
            IndicatorChange::Brightness(percent) => {
                self.indicator.show_brightness(monitor.as_ref(), percent)
            }
        }
    }

    /// The monitor of the focused workspace, falling back to the first output.
    fn active_monitor(&self) -> Option<gdk::Monitor> {
        let display = gdk::Display::default()?;
        let connector = self.state.borrow().focused_connector();

        let monitors = display.monitors();
        if let Some(connector) = connector {
            for index in 0..monitors.n_items() {
                let Some(monitor) = monitors.item(index).and_downcast::<gdk::Monitor>() else {
                    continue;
                };
                let name = monitor.connector().map(|value| value.to_string());
                if name.as_deref() == Some(connector.as_str()) {
                    return Some(monitor);
                }
            }
        }

        monitors.item(0).and_downcast::<gdk::Monitor>()
    }

    /// Routes a core event: state events update the shell state and redraw
    /// what changed, the rest go to the window they concern.
    pub(super) fn apply(&self, event: Event) {
        match event {
            Event::Workspaces(event) => self.update(|state| state.apply_workspaces(event)),
            Event::SystemStats(event) => self.update(|state| state.apply_stats(event)),
            Event::Audio(event) => self.update(|state| state.apply_audio(event)),
            Event::Battery(event) => self.update(|state| state.apply_battery(event)),
            Event::Brightness(event) => self.update(|state| state.apply_brightness(event)),
            Event::IdleInhibit(event) => self.update(|state| state.apply_idle_inhibit(event)),
            Event::PowerProfiles(event) => {
                self.update(|state| state.apply_power_profiles(event));
            }
            Event::Network(NetworkEvent::OperationFailed(message)) => {
                self.quick_settings.set_network_error(&message);
            }
            Event::Network(NetworkEvent::ActivationFailed(failure)) => {
                self.quick_settings.set_activation_failure(&failure);
            }
            Event::Network(event) => self.update(|state| state.apply_network(event)),
            Event::Bluetooth(BluetoothEvent::PairingRequested(prompt)) => {
                self.quick_settings.show_pairing_prompt(&prompt);
            }
            Event::Bluetooth(BluetoothEvent::OperationFailed(message)) => {
                self.quick_settings.set_bluetooth_error(&message);
            }
            Event::Bluetooth(event) => self.update(|state| state.apply_bluetooth(event)),
            Event::KdeConnect(KdeConnectEvent::OperationFailed(message)) => {
                self.quick_settings.set_kdeconnect_error(&message);
            }
            Event::KdeConnect(KdeConnectEvent::FilesReady(path)) => {
                let quick_settings = Rc::clone(&self.quick_settings);
                glib::spawn_future_local(async move {
                    if let Err(error) = open_folder(&path).await {
                        tracing::warn!(%error, path, "opening a device's files failed");
                        quick_settings.set_kdeconnect_error("No app could open the files");
                    }
                });
            }
            Event::KdeConnect(event) => self.update(|state| state.apply_kdeconnect(event)),
            Event::Tray(event) => self.update(|state| state.apply_tray(event)),
            Event::Media(MediaEvent::WriteFailed(message)) => {
                tracing::warn!(%message, "a media command failed");
            }
            Event::Media(event) => self.update(|state| state.apply_media(event)),
            Event::PanelFeed(PanelFeedEvent::Snapshot(snapshot)) => {
                self.center_panel.set_feed(Some(&snapshot));
            }
            Event::PanelFeed(PanelFeedEvent::Unavailable) => self.center_panel.set_feed(None),
            Event::Auth(AuthEvent::Finished(result)) => {
                self.lock_screen.handle_auth(&result);
            }
            Event::Polkit(event) => self.apply_polkit_event(event),
            Event::Power(event) => self.apply_power_event(event),
            Event::SessionLock(event) => self.apply_session_lock(event),
            Event::Menu(event) => self.apply_menu_event(event),
            Event::Monitors(MonitorEvent::Snapshot { layout, .. })
            | Event::Monitors(MonitorEvent::LayoutChanged(layout)) => {
                self.notifications.set_layout(&layout);
            }
            Event::Monitors(_) => {}
            Event::Notifications(event) => self.apply_notification_event(event),
        }
    }

    /// Changes the shell state, then redraws what changed. The state borrow
    /// ends before any window runs.
    fn update(&self, change: impl FnOnce(&mut ShellState) -> Update) {
        let update = change(&mut self.state.borrow_mut());
        if let Some(domain) = update.redraw {
            self.render(domain);
        }
        if let Some(change) = update.indicator {
            self.show_indicator(change);
        }
    }

    fn apply_notification_event(&self, event: NotificationEvent) {
        if self.notification_history.apply(&event) {
            self.center_panel.refresh_notifications();
        }
        match event {
            NotificationEvent::Snapshot(model) => {
                self.notifications.apply_snapshot(&model);
                self.quick_settings.set_dnd(model.settings.dont_disturb);
            }
            NotificationEvent::Received { notification, .. } => {
                self.notifications.received(&notification);
            }
            NotificationEvent::Closed { id, .. } => self.notifications.closed(id),
            NotificationEvent::DndChanged { enabled } => {
                self.notifications.set_dnd(enabled);
                self.quick_settings.set_dnd(enabled);
            }
            NotificationEvent::Archived(_)
            | NotificationEvent::Forgotten(_)
            | NotificationEvent::HistoryCleared
            | NotificationEvent::Invoked { .. } => {}
            NotificationEvent::Unavailable => self.quick_settings.set_dnd_unavailable(),
        }
    }

    fn apply_menu_event(&self, event: MenuEvent) {
        match event {
            MenuEvent::Opened { id, menu } => {
                // A menu requested just before the lock must not map a new
                // surface under it.
                if self.lock_screen.is_locked() {
                    self.core.send(MenuCommand::Close(id));
                    return;
                }
                refresh_user_style();
                self.menus
                    .borrow_mut()
                    .open(id, *menu, &self.app, Rc::clone(&self.core));
            }
            MenuEvent::Results {
                id,
                generation,
                items,
                ..
            } => {
                self.menus.borrow_mut().set_results(&id, generation, items);
            }
            MenuEvent::Failed { id, message } | MenuEvent::ActionFailed { id, message } => {
                self.menus.borrow_mut().show_error(&id, &message);
            }
            MenuEvent::Closed { id } => {
                self.menus.borrow_mut().close(&id);
            }
            MenuEvent::ActionDone { id, after } => match after {
                nosh_core::After::Close => self.core.send(MenuCommand::Close(id)),
                nosh_core::After::Reload => {
                    self.menus.borrow_mut().finish_action(&id);
                    self.core.send(MenuCommand::Reload(id));
                }
                nosh_core::After::None => self.menus.borrow_mut().finish_action(&id),
            },
        }
    }

    /// Carries out what a `nosh <command>` invocation asked for.
    pub(super) fn perform(&self, action: StartupAction) {
        match action {
            StartupAction::Menu(id) => self.open_menu(&id),
            StartupAction::Session => self.open_power_menu(),
            StartupAction::QuickSettings => self.toggle_quick_settings(),
            StartupAction::Settings => self.open_settings(),
            StartupAction::Reload => request_reload(&self.app, &self.reload),
            StartupAction::Lock => self.lock(),
            StartupAction::Command(command) => self.core.send(command),
        }
    }

    /// Sends a request to the core. The window appears when `Opened` arrives.
    fn open_menu(&self, id: &str) {
        if self.lock_screen.is_locked() {
            return;
        }
        self.core.send(MenuCommand::Open(id.to_string()));
    }

    fn open_power_menu(&self) {
        if self.lock_screen.is_locked() {
            return;
        }
        let monitor = self.active_monitor();
        self.power_menu.open(monitor.as_ref());
    }

    fn open_settings(&self) {
        if self.lock_screen.is_locked() {
            return;
        }
        self.quick_settings.close();
        self.settings.present();
    }

    fn toggle_quick_settings(&self) {
        if self.lock_screen.is_locked() {
            return;
        }
        let monitor = self.active_monitor();
        self.quick_settings.toggle(monitor.as_ref());
    }

    /// Connects the handlers that need the whole `Ui`. Call once, right after
    /// it is wrapped in an `Rc`.
    pub(super) fn connect_handlers(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        // The power menu's Lock goes through the same path as a logind lock,
        // so menus, quick settings and a polkit prompt close first.
        self.power_menu.set_lock_handler(Rc::new(move || {
            if let Some(ui) = weak.upgrade() {
                ui.lock();
            }
        }));
    }

    /// Closes the transient panels and locks the session.
    fn lock(&self) {
        self.quick_settings.close();
        self.power_menu.close();
        self.settings.close();
        // Closing the centre panel also sends `close` to the panel feed script.
        self.center_panel.close_now();
        let menus = self.menus.borrow_mut().close_all();
        for id in menus {
            self.core.send(MenuCommand::Close(id));
        }
        // A prompt opened before the lock must not wait behind the lock screen.
        self.polkit_prompt.cancel();
        self.lock_screen.lock();
        self.apply_lock_to_popups();
    }

    /// Tells the passive overlays whether a session lock is held. A lock
    /// forbids mapping a new surface, so both must stay hidden while it lasts.
    pub(super) fn apply_lock_to_popups(&self) {
        set_passive_overlays_locked(
            &self.notifications,
            &self.indicator,
            self.lock_screen.is_locked(),
        );
    }

    fn apply_session_lock(&self, event: SessionLockEvent) {
        match event {
            SessionLockEvent::Lock => {
                if self.lock_screen.is_confirmed() {
                    // A suspend waits for this answer, also when the screen
                    // was locked before the request came.
                    self.core.send(SessionLockCommand::Locked);
                } else if !self.lock_screen.is_locked() {
                    self.lock();
                }
            }
            SessionLockEvent::Unlock => {
                tracing::debug!("logind asked to unlock, the lock screen unlocks through PAM");
            }
            SessionLockEvent::Unavailable => {}
        }
    }

    fn apply_polkit_event(&self, event: PolkitEvent) {
        if self.lock_screen.is_locked() {
            // A lock surface cannot host the prompt, and showing it after the
            // unlock would surprise the user. The cookie is dropped so polkitd
            // sees the request end.
            if let PolkitEvent::Prompt(prompt) = &event {
                tracing::debug!(
                    action = %prompt.action_id,
                    "cancelling a polkit prompt while the session is locked"
                );
                self.core.send(PolkitCommand::Cancel {
                    cookie: prompt.cookie.clone(),
                });
            }
            return;
        }
        let monitor = self.active_monitor();
        self.polkit_prompt.handle_event(&event, monitor.as_ref());
    }

    fn apply_power_event(&self, event: PowerEvent) {
        match event {
            PowerEvent::Snapshot(model) => {
                self.power_menu.set_power(&model);
            }
            PowerEvent::ActionStarted(action) => {
                tracing::info!(action = action.as_str(), "session action sent");
            }
            PowerEvent::ActionCompleted(_) => self.power_menu.close(),
            PowerEvent::ActionFailed { action, message } => {
                tracing::warn!(action = action.as_str(), %message, "session action failed");
                self.power_menu.show_failure(action, &message);
            }
            PowerEvent::Unavailable => self.power_menu.set_unavailable(),
        }
    }
}

/// The defaults from `config.toml`, the settings in effect with the saved
/// overrides on top, and where the overrides are saved. A file that cannot be
/// read is logged and left out.
fn load_settings() -> (
    nosh_core::ShellSettings,
    nosh_core::ShellSettings,
    Option<std::path::PathBuf>,
) {
    let paths = match nosh_core::NoshPaths::from_env() {
        Ok(paths) => paths,
        Err(error) => {
            tracing::error!(%error, "the config paths could not be resolved");
            return Default::default();
        }
    };
    let defaults = nosh_core::load_default_settings(&paths.config()).unwrap_or_else(|error| {
        tracing::error!(%error, "the settings in config.toml could not be loaded");
        nosh_core::ShellSettings::default()
    });
    let overrides = paths.settings_overrides();
    let layer = nosh_core::load_settings_overrides(&overrides).unwrap_or_else(|error| {
        tracing::error!(%error, "the saved settings could not be loaded");
        nosh_core::SettingsLayer::default()
    });
    let current = layer.over(&defaults);
    (defaults, current, Some(overrides))
}

/// Quits the shell so that `app::run` starts it again. The restart keeps the
/// process id, so a service manager sees no exit.
fn request_reload(app: &gtk::Application, reload: &Cell<bool>) {
    tracing::info!("reloading the shell");
    reload.set(true);
    app.quit();
}

/// Opens a local folder in the default file manager, with a token that lets
/// it raise its window.
async fn open_folder(path: &str) -> Result<(), glib::Error> {
    let uri = gtk::gio::File::for_path(path).uri();
    let context = gdk::Display::default().map(|display| display.app_launch_context());
    gtk::gio::AppInfo::launch_default_for_uri_future(&uri, context.as_ref()).await
}

/// Gives a new bar everything the existing bars already show.
fn draw_bar(bar: &mut BarWindow, state: &ShellState) {
    bar.set_workspaces(&state.workspaces);
    bar.set_stats(&state.stats);
    bar.set_audio(&state.audio);
    bar.set_battery(&state.battery);
    bar.set_idle_inhibit(&state.idle_inhibit);
    bar.set_network(&state.network);
    bar.set_bluetooth(&state.bluetooth);
    bar.set_kdeconnect(&state.kdeconnect);
    bar.set_tray(&state.tray, &state.tray_menus);
    bar.set_media(&state.media);
}
