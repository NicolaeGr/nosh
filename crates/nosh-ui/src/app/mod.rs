//! The GTK application: startup, the command line, and the event loop.

mod cli;
mod state;
mod style;
mod ui;

use std::cell::RefCell;
use std::error::Error;
use std::rc::Rc;

use gtk::gdk;
use gtk::glib;
use gtk::prelude::*;
use gtk4 as gtk;
use nosh_core::Core;

use cli::{startup_action, StartupAction};
pub(crate) use style::css_provider;
use style::install_css;
use ui::Ui;

#[cfg(all(feature = "dev", feature = "stable"))]
compile_error!("features `dev` and `stable` are mutually exclusive");

pub const APP_ID: &str = if cfg!(feature = "dev") {
    "com.nicolaegr.nosh.dev"
} else {
    "com.nicolaegr.nosh"
};

pub fn run(arguments: Vec<std::ffi::OsString>) -> Result<u8, Box<dyn Error>> {
    let app = gtk::Application::builder()
        .application_id(APP_ID)
        .flags(gtk::gio::ApplicationFlags::HANDLES_COMMAND_LINE)
        .build();

    let pending: Rc<RefCell<Vec<StartupAction>>> = Rc::new(RefCell::new(Vec::new()));
    let ui_slot: Rc<RefCell<Option<Rc<Ui>>>> = Rc::new(RefCell::new(None));

    app.connect_startup(|_| install_css());

    // Every way of quitting ends here, before GTK destroys the windows.
    {
        let ui_slot = Rc::clone(&ui_slot);
        app.connect_shutdown(move |_| {
            let Some(ui) = ui_slot.borrow_mut().take() else {
                return;
            };
            ui.core.shutdown();
            if ui.lock_screen.is_locked() {
                // Tearing the lock down properly would unlock the session. The
                // compositor keeps it locked when the client just goes away,
                // and the next start takes the lock over.
                tracing::info!("quitting while locked; the session stays locked");
                std::process::exit(0);
            }
        });
    }

    // A secondary `nosh <command>` forwards its command line to the running
    // instance, which owns the windows.
    {
        let ui_slot = Rc::clone(&ui_slot);
        let pending = Rc::clone(&pending);
        app.connect_command_line(move |app, command_line| {
            if let Some(action) = startup_action(&command_line.arguments()) {
                // Before the first activation there is no UI yet; the action
                // waits until there is.
                let ui = ui_slot.borrow().clone();
                match ui {
                    Some(ui) => ui.perform(action),
                    None => pending.borrow_mut().push(action),
                }
            }
            app.activate();
            glib::ExitCode::SUCCESS
        });
    }

    {
        let ui_slot = Rc::clone(&ui_slot);
        let pending = Rc::clone(&pending);
        app.connect_activate(move |app| {
            if ui_slot.borrow().is_some() {
                return;
            }

            if !gtk4_layer_shell::is_supported() {
                eprintln!("nosh: gtk4-layer-shell is not available on this display server");
                app.quit();
                return;
            }

            // Start the core only in the primary instance. A secondary
            // `nosh <command>` process forwards its command line and exits
            // without opening audio, battery, or tray connections.
            let core = match Core::start() {
                Ok(core) => Rc::new(core),
                Err(error) => {
                    eprintln!("nosh: {error}");
                    app.quit();
                    return;
                }
            };
            let events = core.subscribe();

            let ui = Rc::new(Ui::new(app.clone(), Rc::clone(&core)));
            ui.connect_handlers();
            {
                let weak = Rc::downgrade(&ui);
                ui.lock_screen.set_unlocked_handler(Rc::new(move || {
                    if let Some(ui) = weak.upgrade() {
                        ui.apply_lock_to_popups();
                        ui.sync_bars();
                    }
                }));
            }
            if ui.lock_screen.lock_if_pending() {
                tracing::info!("re-acquiring the session lock from the previous run");
                ui.apply_lock_to_popups();
            }
            ui.sync_bars();

            if let Some(display) = gdk::Display::default() {
                // The monitor list (and its signal handler) outlives any single
                // bar, so hold the UI only weakly here.
                let weak = Rc::downgrade(&ui);
                display.monitors().connect_items_changed(move |_, _, _, _| {
                    if let Some(ui) = weak.upgrade() {
                        ui.sync_bars();
                    }
                });
            }

            let pending: Vec<StartupAction> = pending.borrow_mut().drain(..).collect();
            ui_slot.borrow_mut().replace(Rc::clone(&ui));
            quit_on_signals(app);
            for action in pending {
                ui.perform(action);
            }

            let events = events.clone();
            // The future lives for the whole GLib loop. Keep the UI weak so it
            // stops holding the window tree alive after shutdown.
            let weak = Rc::downgrade(&ui);
            glib::spawn_future_local(async move {
                while let Ok(event) = events.recv().await {
                    let Some(ui) = weak.upgrade() else {
                        break;
                    };
                    ui.apply(event);
                }
            });
        });
    }

    Ok(app.run_with_args_os(&arguments).into())
}

/// Quits cleanly when the session manager or a terminal stops the shell, so
/// the state is written and child processes end.
fn quit_on_signals(app: &gtk::Application) {
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        let app = app.downgrade();
        glib_unix::unix_signal_add_local(signal, move || {
            tracing::info!(signal, "stopping on a signal");
            if let Some(app) = app.upgrade() {
                app.quit();
            }
            glib::ControlFlow::Continue
        });
    }
}
