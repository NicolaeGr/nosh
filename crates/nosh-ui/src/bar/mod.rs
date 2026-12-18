mod battery;
mod bluetooth;
mod idle_inhibitor;
mod kdeconnect;
mod media;
mod network;
mod stats;
pub(crate) mod time;
mod tray;
mod volume;
mod workspaces;

pub use battery::Battery;
pub use bluetooth::Bluetooth;
pub use idle_inhibitor::IdleInhibitor;
pub use kdeconnect::KdeConnect;
pub use network::Network;
pub use stats::SystemStats;
pub use tray::Tray;
pub use volume::Volume;
pub use workspaces::Workspaces;

use std::collections::HashMap;
use std::rc::Rc;

use gtk::gdk;
use gtk::glib;
use gtk::prelude::*;
use gtk4 as gtk;
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use nosh_core::{
    AudioModel, BatteryModel, BluetoothModel, Core, IdleInhibitState, KdeConnectModel, MediaModel,
    NetworkModel, SystemStats as StatsSnapshot, TrayItemModel, TrayMenu, WorkspaceSnapshot,
};

use crate::center_panel::{CenterPanelWindow, Geometry, Rect, Tab};
use crate::quick_settings::QuickSettingsWindow;

pub struct BarWindow {
    connector: String,
    monitor: gdk::Monitor,
    window: gtk::ApplicationWindow,
    workspaces: Workspaces,
    stats: SystemStats,
    tray: Tray,
    network: Network,
    bluetooth: Bluetooth,
    kdeconnect: KdeConnect,
    idle_inhibitor: IdleInhibitor,
    battery: Battery,
    volume: Volume,
    media: media::Media,
    quick_settings: Rc<QuickSettingsWindow>,
    quick_settings_visible: Option<glib::SignalHandlerId>,
}

impl BarWindow {
    pub fn new(
        app: &gtk::Application,
        monitor: &gdk::Monitor,
        connector: String,
        core: Rc<Core>,
        quick_settings: Rc<QuickSettingsWindow>,
        center_panel: Rc<CenterPanelWindow>,
    ) -> Self {
        let window = gtk::ApplicationWindow::new(app);
        window.set_decorated(false);
        // Do not make the window non-resizable. GTK pins it to its natural
        // width, which breaks the left and right anchors.
        window.set_width_request(1);
        window.set_height_request(1);

        window.init_layer_shell();
        window.set_namespace(Some("nosh-topbar"));
        window.set_layer(Layer::Top);
        window.set_anchor(Edge::Top, true);
        window.set_anchor(Edge::Left, true);
        window.set_anchor(Edge::Right, true);
        window.set_keyboard_mode(KeyboardMode::None);
        window.set_monitor(Some(monitor));
        window.auto_exclusive_zone_enable();

        window.add_css_class("Bar");
        for class in ["min-h-6", "px-1", "py-0", "mx-1", "text-sm", "font-bold"] {
            window.add_css_class(class);
        }
        if cfg!(feature = "dev") {
            window.add_css_class("secondary-instance");
        }

        let bar = gtk::CenterBox::new();
        bar.add_css_class("BarRoot");
        bar.add_css_class("min-h-6");
        bar.set_hexpand(true);

        let workspaces = Workspaces::new(Rc::clone(&core));
        let stats = SystemStats::new();
        let tray = Tray::new(Rc::clone(&core));
        let network = Network::new();
        let bluetooth = Bluetooth::new();
        let kdeconnect = KdeConnect::new();
        let idle_inhibitor = IdleInhibitor::new(Rc::clone(&core));
        let battery = Battery::new();
        let volume = Volume::new(core);

        let (quick_settings_button, quick_settings_icon) = icon_button();
        quick_settings_icon.set_icon_name(Some("preferences-other-symbolic"));
        quick_settings_button.set_tooltip_text(Some("Quick settings"));
        // These icons have no menu of their own. Quick settings shows the same
        // state, so they open it too.
        for button in [
            &quick_settings_button,
            network.widget(),
            bluetooth.widget(),
            kdeconnect.widget(),
            battery.widget(),
        ] {
            let quick_settings = Rc::clone(&quick_settings);
            let monitor = monitor.clone();
            button.connect_clicked(move |_| {
                quick_settings.toggle(Some(&monitor));
            });
        }
        // The quick settings window outlives individual bars, so this handler
        // must not keep the bar's button alive, and `destroy()` disconnects it.
        let quick_settings_visible = {
            let button = quick_settings_button.downgrade();
            quick_settings
                .window()
                .connect_visible_notify(move |window| {
                    let Some(button) = button.upgrade() else {
                        return;
                    };
                    set_class(&button, "is-open", window.is_visible());
                })
        };

        let left = section(gtk::Align::Start);
        let left_island = island("IslandStart");
        left_island.append(workspaces.widget());
        left.append(&left_island);
        bar.set_start_widget(Some(&left));

        let center = section(gtk::Align::Center);
        let center_island = island("IslandCenter");
        let clock = time::Clock::new();
        let media = media::Media::new();
        center_island.append(clock.button());
        center_island.append(media.section());
        center.append(&center_island);
        bar.set_center_widget(Some(&center));

        {
            let panel = Rc::clone(&center_panel);
            let monitor = monitor.clone();
            // These widgets live inside the bar, and the handler lives on them,
            // so holding them strongly would keep the bar alive after
            // `destroy()` (for example when a monitor is unplugged).
            let island = center_island.downgrade();
            let root = bar.downgrade();
            let clock_label = clock.label().downgrade();
            let media_button = media.button().downgrade();
            let open: Rc<dyn Fn(Tab, bool)> = Rc::new(move |tab, hover| {
                if panel.is_open() {
                    return;
                }
                let (Some(island), Some(root), Some(clock_label), Some(media_button)) = (
                    island.upgrade(),
                    root.upgrade(),
                    clock_label.upgrade(),
                    media_button.upgrade(),
                ) else {
                    return;
                };
                let Some(island_rect) = bounds(&island, &root) else {
                    return;
                };
                let Some(clock_rect) = bounds(&clock_label, &root) else {
                    return;
                };
                // The player may be hidden when nothing is playing. In that
                // case the clock is the only header anchor.
                let media_rect = bounds(&media_button, &root).unwrap_or(clock_rect);
                let restore = island.clone();
                let fallback = restore.clone();
                island.set_opacity(0.0);
                let opened = panel.open(
                    Some(&monitor),
                    Geometry {
                        island: island_rect,
                        clock: clock_rect,
                        media: media_rect,
                    },
                    &time::now_text(),
                    tab,
                    hover,
                    move || restore.set_opacity(1.0),
                );
                if !opened {
                    fallback.set_opacity(1.0);
                }
            });

            let pending: Rc<std::cell::RefCell<Option<glib::SourceId>>> =
                Rc::new(std::cell::RefCell::new(None));

            let open_click = Rc::clone(&open);
            clock
                .button()
                .connect_clicked(move |_| open_click(Tab::Calendar, false));
            let open_click = Rc::clone(&open);
            media
                .button()
                .connect_clicked(move |_| open_click(Tab::Media, false));

            attach_hover(&center_island, media.button().clone(), open, pending);
        }

        let right = section(gtk::Align::End);
        right.add_css_class("Right");
        let right_island = island("IslandEnd");
        right_island.append(stats.widget());
        right_island.append(tray.widget());
        right_island.append(network.widget());
        right_island.append(bluetooth.widget());
        right_island.append(kdeconnect.widget());
        right_island.append(idle_inhibitor.widget());
        right_island.append(battery.widget());
        right_island.append(volume.widget());
        right_island.append(&quick_settings_button);
        right.append(&right_island);
        bar.set_end_widget(Some(&right));

        window.set_child(Some(&bar));

        Self {
            connector,
            monitor: monitor.clone(),
            window,
            workspaces,
            stats,
            tray,
            network,
            bluetooth,
            kdeconnect,
            idle_inhibitor,
            battery,
            volume,
            media,
            quick_settings,
            quick_settings_visible: Some(quick_settings_visible),
        }
    }

    /// The monitor this bar was created for. A replugged output comes back as
    /// a new monitor object, so the caller compares it to recreate the bar.
    pub fn monitor(&self) -> &gdk::Monitor {
        &self.monitor
    }

    pub fn present(&self) {
        self.window.present();
    }

    pub fn destroy(&mut self) {
        if let Some(handler) = self.quick_settings_visible.take() {
            self.quick_settings.window().disconnect(handler);
        }
        self.window.destroy();
    }

    pub fn set_workspaces(&mut self, snapshot: &WorkspaceSnapshot) {
        self.workspaces.render(snapshot, &self.connector);
    }

    pub fn set_stats(&mut self, stats: &StatsSnapshot) {
        self.stats.render(stats);
    }

    pub fn set_tray(&mut self, items: &[TrayItemModel], menus: &HashMap<String, TrayMenu>) {
        self.tray.render(items, menus);
    }

    pub fn set_idle_inhibit(&mut self, state: &IdleInhibitState) {
        self.idle_inhibitor.render(state);
    }

    pub fn set_battery(&mut self, model: &BatteryModel) {
        self.battery.render(model);
    }

    pub fn set_audio(&self, model: &AudioModel) {
        self.volume.render(model);
    }

    pub fn set_media(&self, model: &MediaModel) {
        self.media.render(model);
    }

    pub fn set_network(&self, model: &NetworkModel) {
        self.network.render(model);
    }

    pub fn set_bluetooth(&self, model: &BluetoothModel) {
        self.bluetooth.render(model);
    }

    pub fn set_kdeconnect(&self, model: &KdeConnectModel) {
        self.kdeconnect.render(model);
    }
}

/// Hovering the centre island for a moment opens the panel. The tab follows
/// the part of the island under the pointer when the delay fires, so sliding
/// from the clock onto the player opens the media tab. Leaving before the delay
/// fires cancels the open.
fn attach_hover(
    island: &gtk::Box,
    media: gtk::Button,
    open: Rc<dyn Fn(Tab, bool)>,
    pending: Rc<std::cell::RefCell<Option<glib::SourceId>>>,
) {
    const HOVER_OPEN_MS: u64 = 500;

    let pointer: Rc<std::cell::Cell<(f64, f64)>> = Rc::new(std::cell::Cell::new((0.0, 0.0)));
    let motion = gtk::EventControllerMotion::new();
    {
        let open = Rc::clone(&open);
        let pending = Rc::clone(&pending);
        // The controller lives on the island itself, so weak references keep
        // the controller from rooting the island.
        let island = island.downgrade();
        let media = media.downgrade();
        let pointer = Rc::clone(&pointer);
        motion.connect_enter(move |_, x, y| {
            cancel_hover(&pending);
            pointer.set((x, y));
            let open = Rc::clone(&open);
            let fired = Rc::clone(&pending);
            let island = island.clone();
            let media = media.clone();
            let pointer = Rc::clone(&pointer);
            let source = glib::timeout_add_local(
                std::time::Duration::from_millis(HOVER_OPEN_MS),
                move || {
                    *fired.borrow_mut() = None;
                    if let (Some(island), Some(media)) = (island.upgrade(), media.upgrade()) {
                        let (x, y) = pointer.get();
                        open(tab_at(&island, &media, x, y), true);
                    }
                    glib::ControlFlow::Break
                },
            );
            *pending.borrow_mut() = Some(source);
        });
    }
    {
        let pointer = Rc::clone(&pointer);
        motion.connect_motion(move |_, x, y| pointer.set((x, y)));
    }
    {
        let pending = Rc::clone(&pending);
        motion.connect_leave(move |_| cancel_hover(&pending));
    }
    island.add_controller(motion);
}

/// Which tab the pointer is over, using hit testing so the check still works
/// when the pointer sits on the media label or icon inside the button.
fn tab_at(island: &gtk::Box, media: &gtk::Button, x: f64, y: f64) -> Tab {
    let media: gtk::Widget = media.clone().upcast();
    let mut hit = island.pick(x, y, gtk::PickFlags::DEFAULT);
    while let Some(widget) = hit {
        if widget == media {
            return Tab::Media;
        }
        hit = widget.parent();
    }
    Tab::Calendar
}

fn cancel_hover(pending: &std::cell::RefCell<Option<glib::SourceId>>) {
    if let Some(source) = pending.take() {
        source.remove();
    }
}

/// A widget rectangle relative to the bar root, in monitor coordinates.
fn bounds(widget: &impl IsA<gtk::Widget>, root: &impl IsA<gtk::Widget>) -> Option<Rect> {
    let rect = widget.compute_bounds(root)?;
    Some(Rect {
        x: rect.x().round() as i32,
        y: rect.y().round() as i32,
        width: rect.width().round().max(1.0) as i32,
        height: rect.height().round().max(1.0) as i32,
    })
}

/// One of the three bar sections. Only the outer sections expand.
fn section(align: gtk::Align) -> gtk::Box {
    let outer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    outer.set_halign(align);
    outer.set_valign(gtk::Align::Start);
    outer.set_hexpand(align != gtk::Align::Center);
    outer
}

/// A floating island surface.
fn island(class: &str) -> gtk::Box {
    let island = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    island.add_css_class("Island");
    island.add_css_class(class);
    island.set_valign(gtk::Align::Start);
    island
}

/// A square bar button holding one symbolic icon, as used by the indicators
/// on the right. The caller sets the icon name and any click action.
fn icon_button() -> (gtk::Button, gtk::Image) {
    let button = gtk::Button::new();
    button.add_css_class("square-icon");
    button.set_focus_on_click(false);
    let icon = gtk::Image::new();
    button.set_child(Some(&icon));
    (button, icon)
}

/// Adds or removes one CSS class.
fn set_class(widget: &impl IsA<gtk::Widget>, class: &str, on: bool) {
    if on {
        widget.add_css_class(class);
    } else {
        widget.remove_css_class(class);
    }
}
