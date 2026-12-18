//! The two-column toggle grid.
//!
//! Controls whose core service does not exist yet stay visible and insensitive.
//! Power profiles are a soft dependency, so that control hides when the daemon
//! is missing. The settings can hide any control. The shown ones fill the
//! rows two at a time, in a fixed order.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;

use gtk::prelude::*;
use gtk4 as gtk;
use nosh_core::kdeconnect::DaemonState;
use nosh_core::{
    ssid_to_utf8, ActivationFailure, ActivationTarget, BluetoothModel, Core, IdleInhibitState,
    KdeConnectCommand, KdeConnectModel, NetworkModel, PairingPrompt, PowerProfile,
    PowerProfilesModel, QuickToggle,
};

use super::bluetooth::BluetoothPanel;
use super::dropdown::Dropdown;
use super::kdeconnect::KdeConnectPanel;
use super::network::{connected_ssid, NetworkPanel, SharedModel, VpnPanel};
use super::rows::{message_label, set_message};
use nosh_core::{IdleInhibitCommand, NetworkCommand, NotificationCommand, PowerProfileCommand};

const BLUETOOTH_UNAVAILABLE: &str = "No Bluetooth adapter, or BlueZ is not running";
const KDECONNECT_MISSING: &str =
    "KDE Connect was not found. Click to look again after installing it.";

/// The dropdowns below the toggles. One is open at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    Network,
    Vpn,
    Bluetooth,
    KdeConnect,
    Power,
}

impl Page {
    const ALL: [Self; 5] = [
        Self::Network,
        Self::Vpn,
        Self::Bluetooth,
        Self::KdeConnect,
        Self::Power,
    ];
}

#[derive(Clone)]
struct Pages {
    network: Rc<NetworkPanel>,
    vpn: Rc<VpnPanel>,
    bluetooth: Rc<BluetoothPanel>,
    kdeconnect: Rc<KdeConnectPanel>,
    power: Dropdown,
}

impl Pages {
    fn is_open(&self, page: Page) -> bool {
        match page {
            Page::Network => self.network.is_open(),
            Page::Vpn => self.vpn.is_open(),
            Page::Bluetooth => self.bluetooth.is_open(),
            Page::KdeConnect => self.kdeconnect.is_open(),
            Page::Power => self.power.is_open(),
        }
    }

    fn set_open(&self, page: Page, open: bool) {
        match page {
            Page::Network => self.network.set_open(open),
            Page::Vpn => self.vpn.set_open(open),
            Page::Bluetooth => self.bluetooth.set_open(open),
            Page::KdeConnect => self.kdeconnect.set_open(open),
            Page::Power => self.power.set_open(open),
        }
    }

    /// Opens `page`, or closes it when it is open, and closes the others.
    fn toggle(&self, page: Page) {
        self.show(page, !self.is_open(page));
    }

    fn show(&self, page: Page, open: bool) {
        for other in Page::ALL.into_iter().filter(|other| *other != page) {
            self.set_open(other, false);
        }
        self.set_open(page, open);
    }

    fn close_all(&self) {
        for page in Page::ALL {
            self.set_open(page, false);
        }
    }
}

pub struct Toggles {
    root: gtk::Box,
    /// The current rows of the grid, top to bottom.
    rows: RefCell<Vec<gtk::Box>>,
    hidden: RefCell<BTreeSet<QuickToggle>>,
    /// The power profiles daemon is running, so its control may show.
    power_present: Cell<bool>,
    core: Rc<Core>,
    airplane: Toggle,
    wifi: Toggle,
    vpn: Toggle,
    bluetooth: Toggle,
    bluetooth_page: Rc<BluetoothPanel>,
    kdeconnect: Toggle,
    kdeconnect_page: Rc<KdeConnectPanel>,
    /// Shared with the click handler, which starts a stopped daemon.
    kdeconnect_daemon: Rc<Cell<DaemonState>>,
    network: Rc<NetworkPanel>,
    vpn_page: Rc<VpnPanel>,
    pages: Pages,
    network_model: SharedModel,
    /// Whether a network model was shown yet.
    network_rendered: Cell<bool>,
    /// The last network or Bluetooth error, while its page is closed.
    network_message: gtk::Label,
    /// The connection the last network error was about.
    network_failure: RefCell<Option<ActivationTarget>>,
    caffeine: Toggle,
    caffeine_active: Rc<Cell<bool>>,
    dnd: Toggle,
    dnd_active: Rc<Cell<bool>>,
    power: Toggle,
    power_list: gtk::Box,
    power_dropdown: Dropdown,
    power_rows: RefCell<Vec<PowerRow>>,
    power_model: RefCell<Option<PowerProfilesModel>>,
}

impl Toggles {
    pub fn new(core: Rc<Core>) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 6);
        root.add_css_class("QuickSettingsToggles");
        root.set_margin_bottom(10);

        let wifi = Toggle::new("Network", "network-wireless-symbolic", "Off", true);
        let bluetooth = Toggle::new("Bluetooth", "bluetooth-symbolic", "Off", true);
        let vpn = Toggle::new("VPN", "network-vpn-symbolic", "Off", true);
        let kde = Toggle::new("KDE Connect", "phone-symbolic", "Not available", true);
        let power = Toggle::new(
            "Power Profile",
            "power-profile-balanced-symbolic",
            "Balanced",
            true,
        );
        let airplane = Toggle::new("Airplane", "airplane-mode-disabled-symbolic", "Off", false);
        let dnd = Toggle::new(
            "Do Not Disturb",
            "notifications-disabled-symbolic",
            "Off",
            false,
        );
        let caffeine = Toggle::new(
            "Caffeine",
            "my-caffeine-off-symbolic",
            "Sleep allowed",
            false,
        );

        wifi.set_available(false, "No Wi-Fi hardware");
        vpn.set_available(false, "No VPN profiles configured");
        bluetooth.set_available(false, BLUETOOTH_UNAVAILABLE);
        kde.set_available(false, KDECONNECT_MISSING);
        dnd.set_available(false, "Notifications are not available yet");
        airplane.set_available(false, "Airplane mode is not available");

        let row0 = toggle_row(&wifi, &bluetooth);
        let row1 = toggle_row(&vpn, &kde);
        let row2 = toggle_row(&power, &airplane);
        let row3 = toggle_row(&dnd, &caffeine);
        for row in [&row0, &row1, &row2, &row3] {
            root.append(row);
        }
        let network_message = message_label();
        root.append(&network_message);

        let power_list = gtk::Box::new(gtk::Orientation::Vertical, 2);
        power_list.add_css_class("PowerProfileList");
        power_list.add_css_class("SliderDropdown");
        let power_dropdown = Dropdown::new(&root, &row2, power.disclosure());
        power_dropdown.set_child(&power_list);

        let network_model = SharedModel::default();
        let network = NetworkPanel::new(
            Rc::clone(&core),
            Rc::clone(&network_model),
            &root,
            &row0,
            wifi.disclosure(),
        );
        let vpn_page = VpnPanel::new(
            Rc::clone(&core),
            Rc::clone(&network_model),
            &root,
            &row1,
            vpn.disclosure(),
        );
        let bluetooth_page =
            BluetoothPanel::new(Rc::clone(&core), &root, &row0, bluetooth.disclosure());
        let kdeconnect_page =
            KdeConnectPanel::new(Rc::clone(&core), &root, &row1, kde.disclosure());
        let pages = Pages {
            network: Rc::clone(&network),
            vpn: Rc::clone(&vpn_page),
            bluetooth: Rc::clone(&bluetooth_page),
            kdeconnect: Rc::clone(&kdeconnect_page),
            power: power_dropdown.clone(),
        };

        {
            let core = Rc::clone(&core);
            let airplane_model = Rc::clone(&network_model);
            let message = network_message.clone();
            airplane.button().connect_clicked(move |_| {
                set_message(&message, "");
                let enabled = airplane_model.borrow().airplane.enabled;
                core.send(NetworkCommand::AirplaneModeSet(!enabled));
            });
        }

        let open_page = |page: Page| {
            let pages = pages.clone();
            let message = network_message.clone();
            move || {
                set_message(&message, "");
                pages.toggle(page);
            }
        };
        let kdeconnect_daemon = Rc::new(Cell::new(DaemonState::Missing));
        let open_kdeconnect = {
            let pages = pages.clone();
            let message = network_message.clone();
            let core = Rc::clone(&core);
            let daemon = Rc::clone(&kdeconnect_daemon);
            move || {
                set_message(&message, "");
                // A stopped daemon starts, and the page shows its progress.
                // A missing one is looked for again, since it may have been
                // installed since.
                if matches!(daemon.get(), DaemonState::Stopped | DaemonState::Missing) {
                    core.send(KdeConnectCommand::Start);
                    pages.show(Page::KdeConnect, true);
                } else {
                    pages.toggle(Page::KdeConnect);
                }
            }
        };
        for (toggle, open) in [
            (&wifi, Rc::new(open_page(Page::Network)) as Rc<dyn Fn()>),
            (&vpn, Rc::new(open_page(Page::Vpn))),
            (&bluetooth, Rc::new(open_page(Page::Bluetooth))),
            (&kde, Rc::new(open_kdeconnect)),
        ] {
            let click = Rc::clone(&open);
            toggle.button().connect_clicked(move |_| click());
            if let Some(disclosure) = toggle.disclosure() {
                disclosure.connect_clicked(move |_| open());
            }
        }

        let caffeine_active = Rc::new(Cell::new(false));
        let dnd_active = Rc::new(Cell::new(false));
        {
            let core = Rc::clone(&core);
            let active = Rc::clone(&dnd_active);
            dnd.button().connect_clicked(move |_| {
                core.send(NotificationCommand::SetDnd(!active.get()));
            });
        }
        {
            let core = Rc::clone(&core);
            let active = Rc::clone(&caffeine_active);
            caffeine.button().connect_clicked(move |_| {
                core.send(IdleInhibitCommand::Set(!active.get()));
            });
        }
        {
            let core = Rc::clone(&core);
            power.button().connect_clicked(move |_| {
                core.send(PowerProfileCommand::Cycle);
            });
        }
        if let Some(disclosure) = power.disclosure() {
            let pages = pages.clone();
            disclosure.connect_clicked(move |_| pages.toggle(Page::Power));
        }

        let toggles = Self {
            root,
            rows: RefCell::new(vec![row0, row1, row2, row3]),
            hidden: RefCell::new(BTreeSet::new()),
            // Hidden until the daemon reports a state.
            power_present: Cell::new(false),
            core,
            airplane,
            wifi,
            vpn,
            bluetooth,
            bluetooth_page,
            kdeconnect: kde,
            kdeconnect_page,
            kdeconnect_daemon,
            network,
            vpn_page,
            pages,
            network_model,
            network_rendered: Cell::new(false),
            network_message,
            network_failure: RefCell::new(None),
            caffeine,
            caffeine_active,
            dnd,
            dnd_active,
            power,
            power_list,
            power_dropdown,
            power_rows: RefCell::new(Vec::new()),
            power_model: RefCell::new(None),
        };
        toggles.render_idle_inhibit(&IdleInhibitState::default());
        toggles.relayout();
        toggles
    }

    /// Hides the given controls and shows the rest.
    pub fn set_hidden(&self, hidden: &BTreeSet<QuickToggle>) {
        if *self.hidden.borrow() == *hidden {
            return;
        }
        *self.hidden.borrow_mut() = hidden.clone();
        self.relayout();
    }

    fn toggle(&self, id: QuickToggle) -> &Toggle {
        match id {
            QuickToggle::Network => &self.wifi,
            QuickToggle::Bluetooth => &self.bluetooth,
            QuickToggle::Vpn => &self.vpn,
            QuickToggle::KdeConnect => &self.kdeconnect,
            QuickToggle::PowerProfile => &self.power,
            QuickToggle::Airplane => &self.airplane,
            QuickToggle::DoNotDisturb => &self.dnd,
            QuickToggle::Caffeine => &self.caffeine,
        }
    }

    /// Rebuilds the rows from the controls that are shown, and moves each
    /// page below the row of its control. Open pages close.
    fn relayout(&self) {
        let shown: Vec<QuickToggle> = {
            let hidden = self.hidden.borrow();
            QuickToggle::ALL
                .into_iter()
                .filter(|id| !hidden.contains(id))
                .filter(|id| *id != QuickToggle::PowerProfile || self.power_present.get())
                .collect()
        };

        for row in self.rows.borrow_mut().drain(..) {
            while let Some(child) = row.first_child() {
                row.remove(&child);
            }
            self.root.remove(&row);
        }

        let mut rows = Vec::new();
        let mut row_of: HashMap<QuickToggle, gtk::Box> = HashMap::new();
        for pair in shown.chunks(2) {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            row.set_homogeneous(true);
            for id in pair {
                row.append(self.toggle(*id).widget());
                row_of.insert(*id, row.clone());
            }
            self.root.insert_child_after(
                &row,
                rows.last()
                    .map(|row: &gtk::Box| row.upcast_ref::<gtk::Widget>()),
            );
            rows.push(row);
        }

        // A page whose control is hidden never opens, but it still needs a
        // place in the column.
        let fallback: gtk::Widget = self.network_message.clone().upcast();
        let after = |id: QuickToggle| -> gtk::Widget {
            row_of
                .get(&id)
                .map(|row| row.clone().upcast())
                .unwrap_or_else(|| fallback.clone())
        };
        self.network.set_after(&after(QuickToggle::Network));
        self.vpn_page.set_after(&after(QuickToggle::Vpn));
        self.bluetooth_page
            .set_after(&after(QuickToggle::Bluetooth));
        self.kdeconnect_page
            .set_after(&after(QuickToggle::KdeConnect));
        self.power_dropdown
            .set_after(&after(QuickToggle::PowerProfile));

        self.root.set_visible(!rows.is_empty());
        *self.rows.borrow_mut() = rows;
    }

    fn set_power_present(&self, present: bool) {
        if self.power_present.replace(present) != present {
            self.relayout();
        }
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    /// DND follows the daemon state, so the toggle flips only after the core
    /// reports the new value.
    pub fn render_dnd(&self, enabled: bool) {
        self.dnd_active.set(enabled);
        self.dnd.set_available(true, "");
        self.dnd.set_on(enabled);
        self.dnd.set_icon(if enabled {
            "notifications-disabled-symbolic"
        } else {
            "notifications-symbolic"
        });
        self.dnd.set_status(if enabled { "On" } else { "Off" });
        self.dnd.set_tooltip(Some(if enabled {
            "Notifications are stored without showing a card"
        } else {
            "Show notification cards"
        }));
    }

    pub fn render_dnd_unavailable(&self) {
        self.dnd_active.set(false);
        self.dnd
            .set_available(false, "The notification daemon is not available");
        self.dnd.set_on(false);
        self.dnd.set_status("Not available");
    }

    pub fn render_idle_inhibit(&self, state: &IdleInhibitState) {
        self.caffeine_active.set(state.active);
        self.caffeine
            .set_available(state.available, "Idle inhibitor is not available");
        self.caffeine.set_on(state.active);
        self.caffeine.set_icon(if state.active {
            "my-caffeine-on-symbolic"
        } else {
            "my-caffeine-off-symbolic"
        });
        self.caffeine.set_status(if !state.available {
            "Not available"
        } else if state.active {
            "Sleep blocked"
        } else {
            "Sleep allowed"
        });
    }

    /// Hides the control when the daemon is missing, following the soft
    /// dependency rule for power profiles.
    pub fn render_power_profiles(&self, model: Option<&PowerProfilesModel>) {
        let Some(model) = model else {
            self.set_power_present(false);
            self.power_dropdown.set_open(false);
            self.power.set_on(false);
            *self.power_model.borrow_mut() = None;
            return;
        };

        self.set_power_present(true);
        self.power.set_available(true, "");
        self.power.set_icon(&model.active.icon_name());
        self.power.set_status(model.active.label());
        // Balanced is the neutral state, so the toggle reads as off.
        self.power.set_on(!model.active.is_balanced());
        self.power.set_tooltip(Some(&match &model.degraded {
            Some(reason) => format!("{} profile. {}", model.active.label(), reason),
            None => format!("{} profile", model.active.label()),
        }));

        let profiles_changed = self
            .power_model
            .borrow()
            .as_ref()
            .map(|previous| previous.profiles != model.profiles)
            .unwrap_or(true);
        *self.power_model.borrow_mut() = Some(model.clone());
        if profiles_changed {
            self.rebuild_power_rows(&model.profiles);
        }

        for row in self.power_rows.borrow().iter() {
            if row.profile == model.active {
                row.button.add_css_class("is-active");
                row.check.set_visible(true);
            } else {
                row.button.remove_css_class("is-active");
                row.check.set_visible(false);
            }
        }
    }

    /// Renders the network toggles from the core state.
    pub fn render_network(&self, model: &NetworkModel) {
        let previous = Rc::clone(&self.network_model.borrow());
        if self.network_rendered.replace(true) && *previous == *model {
            // The core repeats the state after a command failed, to take back
            // a switch that moved on the click.
            self.network.sync_switches();
            return;
        }
        *self.network_model.borrow_mut() = Rc::new(model.clone());
        if resolves(self.network_failure.borrow().as_ref(), &previous, model) {
            self.clear_network_error();
        }

        let airplane = &model.airplane;
        self.airplane.set_available(
            airplane.available,
            "Airplane mode needs NetworkManager or an rfkill radio",
        );
        self.airplane.set_on(airplane.enabled);
        self.airplane.set_icon(airplane.icon_name());
        self.airplane.set_status(if airplane.transitioning {
            "Switching"
        } else if airplane.enabled {
            "On"
        } else {
            "Off"
        });
        if airplane.available {
            self.airplane.set_tooltip(Some(
                "Disables Wi-Fi, mobile, and Bluetooth radios. Wired connections stay on.",
            ));
        }

        let wifi = &model.wifi;
        // The toggle opens the network page, which also controls wired devices.
        // Keep it usable when NetworkManager is up but no Wi-Fi radio exists.
        self.wifi
            .set_available(model.available, "NetworkManager is not available");
        let wired = model.wired.iter().find(|device| device.connected);
        let icon: &str = if airplane.enabled {
            airplane.icon_name()
        } else if let Some(device) = wired {
            device.icon_name()
        } else if wifi.available {
            wifi.icon_name.as_str()
        } else if let Some(device) = model.wired.first() {
            device.icon_name()
        } else {
            "network-wireless-offline-symbolic"
        };
        self.wifi.set_icon(icon);
        self.wifi.set_on(
            !airplane.enabled
                && (wired.is_some()
                    || (wifi.available && wifi.enabled && wifi.active_ssid.is_some())),
        );
        self.wifi.set_status(if airplane.enabled {
            "Airplane"
        } else if let Some(device) = wired {
            device.title()
        } else if !wifi.available {
            model
                .wired
                .first()
                .map(|device| device.status())
                .unwrap_or("No network")
        } else if !wifi.enabled {
            "Wi-Fi off"
        } else {
            wifi.active_ssid.as_deref().unwrap_or("Disconnected")
        });

        if model.available {
            let tooltip = match model.vpn.active_name() {
                Some(vpn) => format!("{} · VPN: {vpn}", model.summary()),
                None => model.summary().to_string(),
            };
            self.wifi.set_tooltip(Some(&tooltip));
        }

        let vpn = &model.vpn;
        self.vpn.set_available(
            !vpn.profiles.is_empty(),
            "No VPN profiles configured in NetworkManager",
        );
        self.vpn.set_on(vpn.active_name().is_some());
        self.vpn.set_icon("network-vpn-symbolic");
        self.vpn.set_status(if let Some(name) = vpn.active_name() {
            name
        } else if vpn.profiles.is_empty() {
            "Not configured"
        } else {
            "Off"
        });
        if !vpn.profiles.is_empty() {
            self.vpn
                .set_tooltip(Some("Open the VPN list to choose a connection"));
        }

        self.network.render();
        self.vpn_page.render();
    }

    pub fn render_bluetooth(&self, model: &BluetoothModel) {
        self.bluetooth
            .set_available(model.available, BLUETOOTH_UNAVAILABLE);
        self.bluetooth.set_icon(model.icon_name());
        self.bluetooth.set_on(model.powered);
        self.bluetooth.set_status(&model.summary());
        if !model.available {
            self.bluetooth_page.set_open(false);
        }
        let powered_changed = self.bluetooth_page.render(model);
        if powered_changed && self.network_model.borrow().airplane.enabled {
            self.core.send(NetworkCommand::Refresh);
        }
    }

    pub fn render_kdeconnect(&self, model: &KdeConnectModel) {
        self.kdeconnect_daemon.set(model.daemon);
        // Clickable while missing, since a click looks for it again.
        self.kdeconnect.set_available(true, KDECONNECT_MISSING);
        let connected = model.connected().next();
        self.kdeconnect
            .set_icon(connected.map_or("phone-symbolic", |device| device.kind.icon_name()));
        self.kdeconnect.set_on(connected.is_some());
        self.kdeconnect.set_status(&model.summary());
        match model.daemon {
            DaemonState::Stopped => self.kdeconnect.set_tooltip(Some("Start KDE Connect")),
            DaemonState::Starting | DaemonState::Running => self.kdeconnect.set_tooltip(None),
            DaemonState::Missing => self.kdeconnect.set_tooltip(Some(KDECONNECT_MISSING)),
        }
        self.kdeconnect_page.render(model);
    }

    pub fn show_kdeconnect_error(&self, message: &str) {
        if self.kdeconnect_page.is_open() {
            self.kdeconnect_page.show_message(message);
        } else {
            set_message(&self.network_message, message);
        }
    }

    pub fn show_pairing_prompt(&self, prompt: &PairingPrompt) {
        self.bluetooth_page.show_prompt(prompt);
    }

    pub fn show_bluetooth_error(&self, message: &str) {
        if self.bluetooth_page.is_open() {
            self.bluetooth_page.show_message(message);
        } else {
            set_message(&self.network_message, message);
        }
    }

    /// Show an error on the open network page, or below the toggles while
    /// both pages are closed.
    pub fn show_network_error(&self, message: &str) {
        self.network_failure.borrow_mut().take();
        self.place_network_error(message);
        self.network.sync_switches();
    }

    /// A connection that NetworkManager started did not come up.
    pub fn show_activation_failure(&self, failure: &ActivationFailure) {
        let name = match &failure.target {
            ActivationTarget::Wifi { ssid } => {
                self.network.activation_failed(ssid, failure.needs_password);
                ssid_to_utf8(ssid)
            }
            ActivationTarget::Vpn { uuid } => self
                .network_model
                .borrow()
                .vpn
                .profiles
                .iter()
                .find(|profile| &profile.uuid == uuid)
                .map_or_else(|| "VPN".to_string(), |profile| profile.name.clone()),
        };
        self.place_network_error(&format!("{name}: {}", failure.reason));
        *self.network_failure.borrow_mut() = Some(failure.target.clone());
    }

    fn place_network_error(&self, message: &str) {
        self.clear_network_error();
        if self.network.is_open() {
            self.network.show_message(message);
        } else if self.vpn_page.is_open() {
            self.vpn_page.show_message(message);
        } else {
            set_message(&self.network_message, message);
        }
    }

    fn clear_network_error(&self) {
        self.network.show_message("");
        self.vpn_page.show_message("");
        set_message(&self.network_message, "");
    }

    pub fn close_dropdowns(&self) {
        self.pages.close_all();
    }

    fn rebuild_power_rows(&self, profiles: &[PowerProfile]) {
        while let Some(child) = self.power_list.first_child() {
            self.power_list.remove(&child);
        }

        let mut rows = Vec::new();
        for profile in profiles {
            let button = gtk::Button::new();
            button.add_css_class("PowerProfileRow");

            let content = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            let label = gtk::Label::new(Some(profile.label()));
            label.add_css_class("PowerProfileName");
            label.set_xalign(0.0);
            label.set_hexpand(true);
            let check = gtk::Image::from_icon_name("object-select-symbolic");
            check.add_css_class("PowerProfileCheck");
            check.set_visible(false);
            content.append(&label);
            content.append(&check);
            button.set_child(Some(&content));

            {
                let core = Rc::clone(&self.core);
                let dropdown = self.power_dropdown.clone();
                let profile = profile.clone();
                button.connect_clicked(move |_| {
                    core.send(PowerProfileCommand::Set(profile.clone()));
                    dropdown.set_open(false);
                });
            }

            self.power_list.append(&button);
            rows.push(PowerRow {
                profile: profile.clone(),
                button,
                check,
            });
        }

        *self.power_rows.borrow_mut() = rows;
    }
}

/// Whether the step from `old` to `new` makes the last error stale. After a
/// failed activation only that connection coming up does: NetworkManager goes
/// back to the previous network by itself.
fn resolves(failed: Option<&ActivationTarget>, old: &NetworkModel, new: &NetworkModel) -> bool {
    let wifi_up = connected_ssid(new).filter(|ssid| connected_ssid(old) != Some(*ssid));
    let vpn_up = |uuid: &str| {
        let active = |model: &NetworkModel| {
            model
                .vpn
                .profiles
                .iter()
                .any(|profile| profile.uuid == uuid && profile.active)
        };
        active(new) && !active(old)
    };
    match failed {
        Some(ActivationTarget::Wifi { ssid }) => wifi_up == Some(ssid_to_utf8(ssid).as_str()),
        Some(ActivationTarget::Vpn { uuid }) => vpn_up(uuid),
        None => {
            let wired = |model: &NetworkModel| -> Vec<(String, bool)> {
                model
                    .wired
                    .iter()
                    .map(|device| (device.interface.clone(), device.enabled))
                    .collect()
            };
            wifi_up.is_some()
                || new.vpn.profiles.iter().any(|profile| vpn_up(&profile.uuid))
                || old.wifi.enabled != new.wifi.enabled
                || old.airplane.enabled != new.airplane.enabled
                || wired(old) != wired(new)
        }
    }
}

struct PowerRow {
    profile: PowerProfile,
    button: gtk::Button,
    check: gtk::Image,
}

fn toggle_row(left: &Toggle, right: &Toggle) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    row.set_homogeneous(true);
    row.append(left.widget());
    row.append(right.widget());
    row
}

struct Toggle {
    root: gtk::Box,
    button: gtk::Button,
    icon: gtk::Image,
    status: gtk::Label,
    disclosure: Option<gtk::Button>,
}

impl Toggle {
    fn new(name: &str, icon: &str, status: &str, with_disclosure: bool) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        root.add_css_class("QuickToggle");
        root.set_hexpand(true);

        let button = gtk::Button::new();
        button.add_css_class("QuickToggleButton");
        button.set_hexpand(true);

        let content = gtk::Box::new(gtk::Orientation::Horizontal, 7);
        content.set_valign(gtk::Align::Center);

        let icon_box = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        icon_box.add_css_class("QuickToggleIcon");
        // Keep the rounded box square instead of letting the two-line label
        // stretch it vertically, and center the icon inside it.
        icon_box.set_halign(gtk::Align::Start);
        icon_box.set_valign(gtk::Align::Center);
        let icon = gtk::Image::from_icon_name(icon);
        icon.set_halign(gtk::Align::Center);
        icon.set_valign(gtk::Align::Center);
        // Fill the fixed-size box so the glyph centers instead of sitting left.
        icon.set_hexpand(true);
        icon.set_vexpand(true);
        icon_box.append(&icon);

        let meta = gtk::Box::new(gtk::Orientation::Vertical, 1);
        meta.set_hexpand(true);
        meta.set_valign(gtk::Align::Center);
        let name = gtk::Label::new(Some(name));
        name.add_css_class("QuickToggleName");
        name.set_xalign(0.0);
        let status = gtk::Label::new(Some(status));
        status.add_css_class("QuickToggleStatus");
        status.set_xalign(0.0);
        status.set_hexpand(true);
        status.set_ellipsize(gtk::pango::EllipsizeMode::End);
        // A long network or device name must not widen the card.
        status.set_max_width_chars(14);
        meta.append(&name);
        meta.append(&status);

        content.append(&icon_box);
        content.append(&meta);
        button.set_child(Some(&content));
        root.append(&button);

        let disclosure = if with_disclosure {
            let divider = gtk::Box::new(gtk::Orientation::Vertical, 0);
            divider.add_css_class("QuickToggleDivider");
            divider.set_size_request(1, -1);
            root.append(&divider);

            let disclosure = gtk::Button::new();
            disclosure.add_css_class("QuickToggleDisclosure");
            disclosure.set_child(Some(&gtk::Image::from_icon_name("pan-down-symbolic")));
            root.append(&disclosure);
            Some(disclosure)
        } else {
            None
        };

        Self {
            root,
            button,
            icon,
            status,
            disclosure,
        }
    }

    fn widget(&self) -> &gtk::Box {
        &self.root
    }

    fn button(&self) -> &gtk::Button {
        &self.button
    }

    fn disclosure(&self) -> Option<&gtk::Button> {
        self.disclosure.as_ref()
    }

    fn set_on(&self, on: bool) {
        if on {
            self.root.add_css_class("on");
        } else {
            self.root.remove_css_class("on");
        }
    }

    fn set_status(&self, text: &str) {
        self.status.set_text(text);
    }

    fn set_tooltip(&self, text: Option<&str>) {
        self.root.set_tooltip_text(text);
    }

    fn set_available(&self, available: bool, tooltip: &str) {
        self.button.set_sensitive(available);
        if let Some(disclosure) = &self.disclosure {
            disclosure.set_sensitive(available);
        }
        if available {
            self.root.remove_css_class("unavailable");
            self.root.set_tooltip_text(None);
        } else {
            self.root.add_css_class("unavailable");
            self.root.set_tooltip_text(Some(tooltip));
        }
    }

    fn set_icon(&self, icon_name: &str) {
        self.icon.set_icon_name(Some(icon_name));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nosh_core::DeviceState;

    fn on(ssid: &str, state: DeviceState) -> NetworkModel {
        let mut model = NetworkModel::default();
        model.wifi.enabled = true;
        model.wifi.active_ssid = Some(ssid.to_string());
        model.wifi.state = state;
        model
    }

    #[test]
    fn falling_back_to_the_old_network_keeps_the_error() {
        let failed = ActivationTarget::Wifi {
            ssid: b"cafe".to_vec(),
        };
        let connecting = on("cafe", DeviceState::NeedAuth);
        let home = on("home", DeviceState::Activated);
        let cafe = on("cafe", DeviceState::Activated);

        assert!(!resolves(Some(&failed), &connecting, &home));
        assert!(resolves(Some(&failed), &connecting, &cafe));
        assert!(!resolves(Some(&failed), &home, &connecting));
    }

    #[test]
    fn a_later_success_clears_a_general_error() {
        let home = on("home", DeviceState::Activated);
        assert!(!resolves(None, &home, &home));

        let mut off = home.clone();
        off.wifi.enabled = false;
        assert!(resolves(None, &home, &off));
        assert!(resolves(None, &on("home", DeviceState::IpConfig), &home));

        // Signal strength alone says nothing about the command.
        let mut weaker = home.clone();
        weaker.wifi.active_strength = Some(10);
        assert!(!resolves(None, &home, &weaker));
    }
}
